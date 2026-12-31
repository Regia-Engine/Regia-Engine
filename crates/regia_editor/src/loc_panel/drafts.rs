// SPDX-License-Identifier: MPL-2.0
//! Draft translations (ADR-16755): text a machine or a person wrote that nobody has reviewed.
//!
//! Drafts are stored apart from the catalogs, in `localization-drafts/<locale>/*.ftl` ([`model::DRAFTS_DIR`]):
//! plain Fluent outside `assets/`, which no cook, package or run of the game reads. A message inside a catalog
//! is a draft too when it carries `# regia-draft:` ([`regia_ui::loc_po::DRAFT_PREFIX`]), and the bundle writer
//! leaves it out. The panel shows a draft with its own state until a reviewer promotes it (the text moves into
//! the catalog as a reviewed translation) or discards it. Every function here writes one undo step.

use std::collections::BTreeSet;

use regia_ecs::prelude::*;
use regia_ui::loc_gather::is_message_id;
use regia_ui::loc_po::{self, DraftOrigin};

use super::model::{self, FileChange, LocProject, err};
use super::ops::LocFilesEdit;
use super::{LocPanel, SetOutcome, push_undo, with_panel};
use crate::data_panels::PanelError;

/// What promoting or discarding drafts did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftsOutcome {
    /// The keys, in the order asked for.
    pub keys: Vec<String>,
    /// The files written.
    pub files: Vec<String>,
    /// Validator warnings on the promoted texts: `(code, message)`.
    pub warnings: Vec<(String, String)>,
}

/// The origin named `name`.
///
/// # Errors
///
/// `loc_panel_draft_bad_origin` for any word but `machine` and `human`.
pub fn parse_origin(name: &str) -> Result<DraftOrigin, PanelError> {
    DraftOrigin::parse(name).ok_or_else(|| {
        err(
            "draft_bad_origin",
            format!("unknown draft origin `{name}` (machine, human)"),
        )
    })
}

/// `changes` with `change` added: a second change of one file keeps the first one's `before`.
fn merge(changes: &mut Vec<FileChange>, change: FileChange) {
    match changes.iter_mut().find(|c| c.path == change.path) {
        Some(first) => first.after = change.after,
        None => changes.push(change),
    }
}

/// Whether the file's text differs after `change`.
fn is_change(change: &FileChange) -> bool {
    change.before.as_deref() != Some(change.after.as_str())
}

/// Puts `change` into `project`, so the next plan sees it.
fn apply(project: &mut LocProject, change: &FileChange) {
    let side = if change.path.starts_with(model::LOCALIZATION_DIR) {
        &mut project.locales
    } else {
        &mut project.drafts
    };
    let at = match side.iter().position(|l| l.locale == change.locale) {
        Some(at) => at,
        None => {
            side.push(model::LocaleFiles {
                locale: change.locale.clone(),
                files: Vec::new(),
            });
            side.len() - 1
        }
    };
    let files = &mut side[at].files;
    match files.iter_mut().find(|(path, _)| *path == change.path) {
        Some((_, text)) => text.clone_from(&change.after),
        None => {
            files.push((change.path.clone(), change.after.clone()));
            files.sort();
        }
    }
}

/// `text` without the messages of `key` that `is_draft` accepts: their comments, lines and one blank line that
/// set them apart.
fn without_drafts(text: &str, key: &str, is_draft: impl Fn(&loc_po::FtlBlock) -> bool) -> String {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let blank = |i: usize| lines.get(i).is_some_and(|l| l.trim_end().is_empty());
    let mut drop = vec![false; lines.len()];
    for block in loc_po::ftl_blocks(text) {
        if block.key != key || !is_draft(&block) {
            continue;
        }
        let (first, end) = block.span;
        for slot in drop.iter_mut().take(end).skip(first) {
            *slot = true;
        }
        if first > 0 {
            if blank(first - 1) {
                drop[first - 1] = true;
            }
        } else if blank(end) {
            drop[end] = true;
        }
    }
    lines
        .iter()
        .zip(drop)
        .filter(|(_, dropped)| !dropped)
        .map(|(line, _)| *line)
        .collect()
}

/// Plans removing every draft of `key` in `locale`: from its draft files and, for marked messages, from its
/// catalog. No change when there is none.
pub(super) fn plan_remove(project: &LocProject, key: &str, locale: &str) -> Vec<FileChange> {
    let catalog = project.files(locale).unwrap_or(&[]).iter();
    let texts = catalog
        .map(|(path, text)| (path, text, without_drafts(text, key, |b| b.draft.is_some())))
        .chain(
            project
                .draft_files(locale)
                .iter()
                .map(|(path, text)| (path, text, without_drafts(text, key, |_| true))),
        );
    texts
        .filter(|(_, before, after)| *before != after)
        .map(|(path, before, after)| FileChange {
            path: path.clone(),
            locale: locale.to_owned(),
            before: Some(before.clone()),
            after,
        })
        .collect()
}

/// The file changes of a reviewed text and the warnings of its check (code, message).
pub(super) type ReviewedPlan = (Vec<FileChange>, Vec<(String, String)>);

/// Plans a reviewed text of `key` ([`model::plan_set`]) and the removal of its drafts, which it replaces. The
/// first change is the catalog's.
pub(super) fn plan_reviewed(
    project: &LocProject,
    key: &str,
    locale: &str,
    text: &str,
) -> Result<ReviewedPlan, PanelError> {
    let planned = model::plan_set(project, key, locale, text)?;
    let mut changes = vec![planned.change.clone()];
    if model::draft_blocks(project, locale).contains_key(key) {
        let mut after = project.clone();
        apply(&mut after, &planned.change);
        for change in plan_remove(&after, key, locale) {
            merge(&mut changes, change);
        }
    }
    Ok((changes, planned.warnings))
}

fn target_locale(project: &LocProject, locale: &str) -> Result<(), PanelError> {
    if project.files(locale).is_none() {
        return Err(err(
            "locale_not_found",
            format!("no locale `{locale}`; locales: {}", project.tags().join(", ")),
        ));
    }
    Ok(())
}

/// Plans writing `text` as the draft of `key` in `locale`: rewritten where the draft is, else added to
/// `localization-drafts/<locale>/` in a file named like the source file that defines the key.
fn plan_draft(
    project: &LocProject,
    key: &str,
    locale: &str,
    text: &str,
    origin: DraftOrigin,
) -> Result<model::PlannedSet, PanelError> {
    if !is_message_id(key) {
        return Err(err("bad_key", format!("`{key}` is not a Fluent message id")));
    }
    target_locale(project, locale)?;
    if locale == project.source {
        return Err(err(
            "draft_source_locale",
            format!("`{locale}` is the source locale; drafts are translations of it"),
        ));
    }
    let Some(source_path) = model::source_file_of(project, key) else {
        return Err(err(
            "key_not_found",
            format!("the source locale `{}` does not define `{key}`", project.source),
        ));
    };
    let hash = model::current_source_hash(project, key);
    let text = text.trim_end_matches(['\n', '\r']).replace("\r\n", "\n");
    let warnings = model::check_text(project, key, locale, &text)?;
    let current = |path: &str| {
        project
            .files(locale)
            .unwrap_or(&[])
            .iter()
            .chain(project.draft_files(locale))
            .find(|(p, _)| p == path)
            .map(|(_, t)| t.clone())
    };
    let (path, before, after) = match model::draft_blocks(project, locale).remove(key) {
        Some((path, block)) => {
            let before = current(&path).unwrap_or_default();
            let after = model::rewrite_block(&before, &block, key, &text, hash.as_deref(), Some(origin));
            (path, Some(before), after)
        }
        None => {
            let name = source_path.rsplit('/').next().unwrap_or("main.ftl");
            let path = format!("{}/{locale}/{name}", model::DRAFTS_DIR);
            let before = current(&path);
            let after = model::append_message(
                before.as_deref().unwrap_or(""),
                key,
                &text,
                hash.as_deref(),
                Some(origin),
            );
            (path, before, after)
        }
    };
    Ok(model::PlannedSet {
        change: FileChange {
            path,
            locale: locale.to_owned(),
            before,
            after,
        },
        warnings,
    })
}

/// The keys to act on, each once, all with a draft in `locale`.
fn drafted_keys(project: &LocProject, locale: &str, keys: &[String]) -> Result<Vec<String>, PanelError> {
    target_locale(project, locale)?;
    if keys.is_empty() {
        return Err(err("draft_not_found", "no key was given"));
    }
    let drafts = model::draft_blocks(project, locale);
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for key in keys {
        if !drafts.contains_key(key) {
            return Err(err(
                "draft_not_found",
                format!("`{key}` has no draft translation in `{locale}`"),
            ));
        }
        if seen.insert(key) {
            out.push(key.clone());
        }
    }
    Ok(out)
}

/// Plans promoting the drafts of `keys` in `locale`: each text becomes the reviewed translation and its draft
/// is removed.
fn plan_promote(
    project: &LocProject,
    locale: &str,
    keys: &[String],
    allow_stale: bool,
) -> Result<(Vec<FileChange>, DraftsOutcome), PanelError> {
    let keys = drafted_keys(project, locale, keys)?;
    let drafts = model::draft_blocks(project, locale);
    let mut project = project.clone();
    let mut changes = Vec::new();
    let mut warnings = Vec::new();
    for key in &keys {
        let Some((path, block)) = drafts.get(key) else {
            continue;
        };
        // A marked message of the catalog is rewritten where it is and keeps its attributes; a message of a
        // draft file moves by its value alone.
        if block.has_attributes && path.starts_with(model::DRAFTS_DIR) {
            return Err(err(
                "draft_attributes",
                format!(
                    "the draft of `{key}` at {path}:{} has attributes, which promoting would lose; move the \
                     message into the catalog by hand",
                    block.line
                ),
            ));
        }
        let current = model::current_source_hash(&project, key);
        let stale = block
            .source_hash
            .as_ref()
            .is_some_and(|h| current.as_ref().is_some_and(|c| c != h));
        if stale && !allow_stale {
            return Err(err(
                "draft_stale",
                format!(
                    "the draft of `{key}` was made against another source text; check it, then promote it as a \
                     stale draft"
                ),
            ));
        }
        let (planned, notes) = plan_reviewed(&project, key, locale, &block.pattern)?;
        warnings.extend(notes);
        for change in planned {
            apply(&mut project, &change);
            merge(&mut changes, change);
        }
    }
    changes.retain(is_change);
    let files = changes.iter().map(|c| c.path.clone()).collect();
    Ok((
        changes,
        DraftsOutcome {
            keys,
            files,
            warnings,
        },
    ))
}

/// Plans removing the drafts of `keys` in `locale`.
fn plan_discard(
    project: &LocProject,
    locale: &str,
    keys: &[String],
) -> Result<(Vec<FileChange>, DraftsOutcome), PanelError> {
    let keys = drafted_keys(project, locale, keys)?;
    let mut project = project.clone();
    let mut changes = Vec::new();
    for key in &keys {
        for change in plan_remove(&project, key, locale) {
            apply(&mut project, &change);
            merge(&mut changes, change);
        }
    }
    changes.retain(is_change);
    let files = changes.iter().map(|c| c.path.clone()).collect();
    Ok((
        changes,
        DraftsOutcome {
            keys,
            files,
            warnings: Vec::new(),
        },
    ))
}

/// Runs `plan` on the files as they are on disk now.
pub(super) fn plan_with<T>(
    world: &mut World,
    plan: impl FnOnce(&LocProject) -> Result<T, PanelError>,
) -> Result<T, PanelError> {
    world.get_resource_or_insert_with(LocPanel::default).reload = true;
    with_panel(world, |panel, _| {
        let project = panel
            .project
            .as_ref()
            .ok_or_else(|| err("io_failed", "the localization files were not read"))?;
        plan(project)
    })
}

/// Writes the changes that change something as one undo step named `label`; returns whether there was one.
pub(super) fn write_changes(
    world: &mut World,
    mut changes: Vec<FileChange>,
    label: String,
    warnings: &[(String, String)],
) -> Result<bool, PanelError> {
    changes.retain(is_change);
    if changes.is_empty() {
        return Ok(false);
    }
    let root =
        crate::mesh_source::project_root(world).ok_or_else(|| err("no_project", "no project is open"))?;
    let step = LocFilesEdit::write(&root, changes, label);
    let mut panel = world.remove_resource::<LocPanel>().unwrap_or_default();
    panel.reload = true;
    panel.warnings = warnings.to_vec();
    panel.error = step.as_ref().err().cloned();
    world.insert_resource(panel);
    push_undo(world, step?);
    Ok(true)
}

/// Writes `text` as the draft translation of `key` in `locale`, outside the catalog; the game does not show it
/// until [`promote`].
///
/// # Errors
///
/// `loc_panel_bad_key`, `loc_panel_locale_not_found`, `loc_panel_draft_source_locale`,
/// `loc_panel_key_not_found`, `loc_panel_empty_text`, `loc_panel_bad_text`, `loc_panel_no_project`,
/// `loc_panel_io_failed`, `loc_panel_conflict`.
pub fn set_draft(
    world: &mut World,
    key: &str,
    locale: &str,
    text: &str,
    origin: DraftOrigin,
) -> Result<SetOutcome, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "loc_panel_draft_set").entered();
    let planned = plan_with(world, |project| plan_draft(project, key, locale, text, origin))?;
    let file = planned.change.path.clone();
    let created = planned.change.before.is_none();
    let changed = write_changes(
        world,
        vec![planned.change],
        format!("draft {key} ({locale})"),
        &planned.warnings,
    )?;
    Ok(SetOutcome {
        file,
        created,
        changed,
        warnings: planned.warnings,
    })
}

/// Makes the drafts of `keys` in `locale` reviewed translations: each text is written into the catalog with the
/// current source hash and the draft is removed. All of them or none; a draft made against another source text is
/// refused unless `allow_stale`.
///
/// # Errors
///
/// `loc_panel_locale_not_found`, `loc_panel_draft_not_found`, `loc_panel_draft_stale`,
/// `loc_panel_draft_attributes`, [`model::plan_set`]'s codes, `loc_panel_no_project`, `loc_panel_io_failed`,
/// `loc_panel_conflict`.
pub fn promote(
    world: &mut World,
    locale: &str,
    keys: &[String],
    allow_stale: bool,
) -> Result<DraftsOutcome, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "loc_panel_draft_promote").entered();
    let (changes, outcome) = plan_with(world, |project| plan_promote(project, locale, keys, allow_stale))?;
    write_changes(
        world,
        changes,
        step_label("promote", &outcome.keys, locale),
        &outcome.warnings,
    )?;
    Ok(outcome)
}

/// Removes the drafts of `keys` in `locale`; reviewed texts stay.
///
/// # Errors
///
/// `loc_panel_locale_not_found`, `loc_panel_draft_not_found`, `loc_panel_no_project`, `loc_panel_io_failed`,
/// `loc_panel_conflict`.
pub fn discard(world: &mut World, locale: &str, keys: &[String]) -> Result<DraftsOutcome, PanelError> {
    let _span = tracing::info_span!(target: "regia_editor", "loc_panel_draft_discard").entered();
    let (changes, outcome) = plan_with(world, |project| plan_discard(project, locale, keys))?;
    write_changes(world, changes, step_label("discard", &outcome.keys, locale), &[])?;
    Ok(outcome)
}

/// The undo step's name: the key, or how many.
fn step_label(verb: &str, keys: &[String], locale: &str) -> String {
    match keys {
        [key] => format!("{verb} draft {key} ({locale})"),
        _ => format!("{verb} {} drafts ({locale})", keys.len()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_a_draft_takes_its_comments_and_one_blank_line() {
        let text = "a = A\r\n\r\n# regia-draft: machine\r\nb = B\r\n    more\r\n\r\nc = C";
        let any = |_: &loc_po::FtlBlock| true;
        assert_eq!(without_drafts(text, "b", any), "a = A\r\n\r\nc = C");
        assert_eq!(
            without_drafts(text, "a", any),
            "# regia-draft: machine\r\nb = B\r\n    more\r\n\r\nc = C"
        );
        assert_eq!(without_drafts(text, "a", |b| b.draft.is_some()), text);
        assert_eq!(without_drafts("a = A\n", "a", any), "");
    }

    #[test]
    fn a_draft_with_attributes_is_not_promoted_in_part() {
        let files = |dir: &str, locale: &str, text: &str| model::LocaleFiles {
            locale: locale.to_owned(),
            files: vec![(format!("{dir}/{locale}/main.ftl"), text.to_owned())],
        };
        let project = LocProject {
            source: "en".to_owned(),
            locales: vec![
                files(model::LOCALIZATION_DIR, "en", "a = A\n    .title = T\n"),
                files(model::LOCALIZATION_DIR, "fr", ""),
            ],
            drafts: vec![files(model::DRAFTS_DIR, "fr", "a = Ah\n    .title = Titre\n")],
            ..LocProject::default()
        };
        let e = plan_promote(&project, "fr", &["a".to_owned()], false).expect_err("refused");
        assert_eq!(e.code, "loc_panel_draft_attributes");
    }
}
