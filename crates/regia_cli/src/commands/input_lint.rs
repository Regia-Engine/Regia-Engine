// SPDX-License-Identifier: MPL-2.0
//! `regia input lint` and `regia input diff` (ADR-14449): offline checks of input binding files.
//!
//! - `lint <config.ron>` reports bindings of two actions that share a key in one context (the same
//!   overlap rule as `regia_input::plan_bind`, through [`regia_input::context_clashes`]), declared
//!   actions with no binding, bindings of undeclared actions, and printable keys a keyboard layout
//!   preset cannot label or labels the same as another bound key;
//! - `diff <old> <new>` compares two `InputConfig` or `InputOverrides` RON files per context and
//!   action: changed, missing and extra bindings, plus the overlapping pairs inside each file. An
//!   overrides file diffed against a config is applied to that config first.
//!
//! Both print text or, with `--json`, one JSON object. Exit status: 0 clean, 1 findings or
//! differences, 2 usage or an unreadable file.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand};
use regia_input::{
    BindPolicy, Binding, BindingClash, InputConfig, InputContext, InputOverrides, InputSource,
    KeyboardLayout, Trigger, context_clashes, is_chord_helper, source_label,
};
use serde_json::{Value, json};

/// `regia input` subcommands.
#[derive(Debug, Subcommand)]
pub enum InputCommand {
    /// Check an input config: shared keys, unbound actions, layout labels.
    #[command(after_help = "\
Examples:
    regia input lint config/input.ron
    regia input lint config/input.ron --allow-shared Gameplay:KeyE:interact,board --json

Exit codes:
    0  no findings
    1  one or more findings
    2  usage error or an unreadable file (input_lint_usage, input_lint_read, input_lint_parse)
")]
    Lint(LintArgs),
    /// Compare two input configs or override files: changed, missing, extra and shared bindings.
    #[command(after_help = "\
Examples:
    regia input diff old/input.ron new/input.ron
    regia input diff defaults.ron overrides.ron --layout qwerty:colemak --json

Exit codes:
    0  the files bind the same inputs
    1  differences or overlapping bindings
    2  usage error or an unreadable file (input_diff_usage, input_diff_read, input_diff_parse)
")]
    Diff(DiffArgs),
}

/// `regia input lint`.
#[derive(Debug, Args)]
pub struct LintArgs {
    /// The `InputConfig` RON file (`config/input.ron`).
    pub config: PathBuf,
    /// A permitted overlap, `CONTEXT:KEY:ACTION,ACTION`; KEY is a key code (`KeyE`), its label
    /// (`E`) or `*` for any shared input. Repeatable.
    #[arg(long = "allow-shared", value_name = "CTX:KEY:A,B")]
    pub allow_shared: Vec<String>,
    /// A declared action that may stay unbound (reserved or set at runtime). Repeatable.
    #[arg(long, value_name = "ACTION")]
    pub optional: Vec<String>,
    /// Print one JSON object on stdout.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// `regia input diff`.
#[derive(Debug, Args)]
pub struct DiffArgs {
    /// The old `InputConfig` or `InputOverrides` RON file.
    pub old: PathBuf,
    /// The new `InputConfig` or `InputOverrides` RON file.
    pub new: PathBuf,
    /// Compare keys by the labels they print in two layout presets, `FROM:TO` (old file in FROM,
    /// new file in TO), instead of by physical position.
    #[arg(long, value_name = "FROM:TO")]
    pub layout: Option<String>,
    /// Print one JSON object on stdout.
    #[arg(long, default_value_t = false)]
    pub json: bool,
}

/// Runs a `regia input` subcommand and returns its exit status.
pub fn run(command: &InputCommand) -> ExitCode {
    let (status, json, text, doc) = match command {
        InputCommand::Lint(args) => {
            let (status, text, doc) = lint_status(args);
            (status, args.json, text, doc)
        }
        InputCommand::Diff(args) => {
            let (status, text, doc) = diff_status(args);
            (status, args.json, text, doc)
        }
    };
    if json {
        println!("{doc}");
    } else if status == 2 {
        eprint!("{text}");
    } else {
        print!("{text}");
    }
    ExitCode::from(status)
}

/// A refused run: a stable error code and its message.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Refusal {
    code: &'static str,
    message: String,
}

fn refusal_output(command: &str, refusal: &Refusal) -> (u8, String, Value) {
    let doc = json!({
        "command": command,
        "ok": false,
        "error": {"code": refusal.code, "message": refusal.message},
    });
    (2, format!("error: {}: {}\n", refusal.code, refusal.message), doc)
}

/// One permitted overlap from `--allow-shared`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SharedAllow {
    context: String,
    key: String,
    first: String,
    second: String,
}

fn parse_allow_shared(text: &str) -> Option<SharedAllow> {
    let mut parts = text.splitn(3, ':');
    let context = parts.next()?.trim();
    let key = parts.next()?.trim();
    let (first, second) = parts.next()?.split_once(',')?;
    let (first, second) = (first.trim(), second.trim());
    if context.is_empty() || key.is_empty() || first.is_empty() || second.is_empty() || first == second {
        return None;
    }
    Some(SharedAllow {
        context: context.into(),
        key: key.into(),
        first: first.into(),
        second: second.into(),
    })
}

/// The key codes a source reads (empty for mouse and pad sources).
fn source_keys(source: &InputSource) -> Vec<String> {
    match source {
        InputSource::Key(key) => vec![key.as_str().to_string()],
        InputSource::Keys2D {
            up,
            down,
            left,
            right,
        } => [up, down, left, right]
            .into_iter()
            .map(|k| k.as_str().to_string())
            .filter(|k| !k.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

/// The names of the inputs two overlapping sources share: common key codes, or the label of the
/// first source for a mouse or pad overlap.
fn shared_inputs(clash: &BindingClash) -> Vec<String> {
    let second = source_keys(&clash.second_input);
    let keys: Vec<String> = source_keys(&clash.first_input)
        .into_iter()
        .filter(|k| second.contains(k))
        .collect();
    if keys.is_empty() {
        vec![source_label(&clash.first_input)]
    } else {
        keys
    }
}

fn allow_matches(allow: &SharedAllow, context: &str, clash: &BindingClash, shared: &[String]) -> bool {
    let pair = (allow.first == clash.first && allow.second == clash.second)
        || (allow.first == clash.second && allow.second == clash.first);
    let key = allow.key == "*"
        || shared.iter().any(|name| {
            name.eq_ignore_ascii_case(&allow.key)
                || source_label(&InputSource::key(name.as_str())).eq_ignore_ascii_case(&allow.key)
        });
    allow.context == context && pair && key
}

/// Compact RON text of a source: the stable form saved files use.
fn source_ron(source: &InputSource) -> String {
    ron::to_string(source).unwrap_or_else(|_| format!("{source:?}"))
}

/// Every lint finding of `config`, in stable order.
fn lint_findings(config: &InputConfig, allows: &[SharedAllow], optional: &BTreeSet<String>) -> Vec<Value> {
    let mut out = Vec::new();
    let policy = BindPolicy::default();
    for (name, context) in &config.contexts {
        let Ok(clashes) = context_clashes(config, name, &policy) else {
            continue;
        };
        for clash in clashes {
            let shared = shared_inputs(&clash);
            if allows.iter().any(|a| allow_matches(a, name, &clash, &shared)) {
                continue;
            }
            out.push(json!({
                "code": "duplicate_key",
                "context": name,
                "first": clash.first,
                "second": clash.second,
                "first_input": source_ron(&clash.first_input),
                "second_input": source_ron(&clash.second_input),
                "shared": shared,
                "message": format!(
                    "{} and {} share {} in context {name}",
                    clash.first,
                    clash.second,
                    shared.join(", ")
                ),
            }));
        }
        for binding in &context.bindings {
            if !config.actions.contains_key(&binding.action) {
                out.push(json!({
                    "code": "undeclared_action",
                    "context": name,
                    "action": binding.action,
                    "message": format!("context {name} binds {} but the config does not declare it", binding.action),
                }));
            }
        }
        out.extend(layout_findings(name, context));
    }
    let bound: BTreeSet<&str> = config
        .contexts
        .values()
        .flat_map(|c| c.bindings.iter().map(|b| b.action.as_str()))
        .collect();
    for action in config.actions.keys() {
        if is_chord_helper(action) || optional.contains(action) || bound.contains(action.as_str()) {
            continue;
        }
        out.push(json!({
            "code": "unbound_action",
            "action": action,
            "message": format!("declared action {action} has no binding in any context"),
        }));
    }
    out
}

/// Whether any preset prints a label on this physical key.
fn printable(key: &str) -> bool {
    let code = regia_input::KeyCode::new(key);
    KeyboardLayout::ALL
        .into_iter()
        .any(|layout| layout.extended_key_label(&code).is_some())
}

/// `layout_no_label` and `layout_label_clash` findings of one context.
fn layout_findings(context_name: &str, context: &InputContext) -> Vec<Value> {
    let mut out = Vec::new();
    let mut keys: Vec<(String, String)> = Vec::new();
    for binding in context.bindings.iter().filter(|b| !is_chord_helper(&b.action)) {
        for key in source_keys(&binding.input) {
            if printable(&key) && !keys.contains(&(key.clone(), binding.action.clone())) {
                keys.push((key, binding.action.clone()));
            }
        }
    }
    for layout in KeyboardLayout::ALL {
        let mut by_label: BTreeMap<&'static str, Vec<(&str, &str)>> = BTreeMap::new();
        for (key, action) in &keys {
            match layout.extended_key_label(&regia_input::KeyCode::new(key.as_str())) {
                Some(label) => by_label.entry(label).or_default().push((key, action)),
                None => out.push(json!({
                    "code": "layout_no_label",
                    "context": context_name,
                    "layout": layout.name(),
                    "action": action,
                    "key": key,
                    "message": format!(
                        "{action} is bound to {key}, which the {} preset leaves unlabeled",
                        layout.name()
                    ),
                })),
            }
        }
        for (label, users) in by_label {
            let distinct_keys: BTreeSet<&str> = users.iter().map(|(k, _)| *k).collect();
            let actions: BTreeSet<&str> = users.iter().map(|(_, a)| *a).collect();
            if distinct_keys.len() < 2 || actions.len() < 2 {
                continue;
            }
            out.push(json!({
                "code": "layout_label_clash",
                "context": context_name,
                "layout": layout.name(),
                "label": label,
                "keys": distinct_keys,
                "actions": actions,
                "message": format!(
                    "the {} preset prints {label} on {} bound to {}",
                    layout.name(),
                    distinct_keys.into_iter().collect::<Vec<_>>().join(" and "),
                    actions.into_iter().collect::<Vec<_>>().join(", ")
                ),
            }));
        }
    }
    out
}

fn read_text(path: &Path, prefix: &'static str) -> Result<String, Refusal> {
    std::fs::read_to_string(path).map_err(|e| Refusal {
        code: prefix,
        message: format!("cannot read {}: {e}", path.display()),
    })
}

/// `regia input lint` as `(exit status, text, JSON document)`.
fn lint_status(args: &LintArgs) -> (u8, String, Value) {
    const COMMAND: &str = "input lint";
    let mut allows = Vec::new();
    for text in &args.allow_shared {
        let Some(allow) = parse_allow_shared(text) else {
            return refusal_output(
                COMMAND,
                &Refusal {
                    code: "input_lint_usage",
                    message: format!("--allow-shared {text:?} is not CONTEXT:KEY:ACTION,ACTION"),
                },
            );
        };
        allows.push(allow);
    }
    let text = match read_text(&args.config, "input_lint_read") {
        Ok(text) => text,
        Err(refusal) => return refusal_output(COMMAND, &refusal),
    };
    let config = match InputConfig::from_ron(&text) {
        Ok(config) => config,
        Err(e) => {
            return refusal_output(
                COMMAND,
                &Refusal {
                    code: "input_lint_parse",
                    message: format!("{}: {e}", args.config.display()),
                },
            );
        }
    };
    let optional: BTreeSet<String> = args.optional.iter().cloned().collect();
    let findings = lint_findings(&config, &allows, &optional);
    let ok = findings.is_empty();
    let mut text = String::new();
    for finding in &findings {
        text.push_str(&format!(
            "{}: {}: {}\n",
            args.config.display(),
            finding["code"].as_str().unwrap_or_default(),
            finding["message"].as_str().unwrap_or_default()
        ));
    }
    let bindings: usize = config.contexts.values().map(|c| c.bindings.len()).sum();
    if ok {
        text.push_str(&format!(
            "OK: {} contexts, {bindings} bindings, no findings\n",
            config.contexts.len()
        ));
    }
    let doc = json!({
        "command": COMMAND,
        "ok": ok,
        "file": args.config.display().to_string(),
        "contexts": config.contexts.len(),
        "bindings": bindings,
        "findings": findings,
    });
    (u8::from(!ok), text, doc)
}

/// One side of a diff as read: a full config, or an overrides file still to be applied.
#[derive(Debug, Clone)]
enum DiffSide {
    Config(InputConfig),
    Overrides(InputOverrides),
}

impl DiffSide {
    fn kind(&self) -> &'static str {
        match self {
            Self::Config(_) => "config",
            Self::Overrides(_) => "overrides",
        }
    }
}

/// Reads an `InputOverrides` file when it parses as one with entries, else an `InputConfig`,
/// else an empty override file.
fn read_side(text: &str) -> Result<DiffSide, String> {
    let overrides = InputOverrides::from_ron(text);
    if let Ok(o) = &overrides
        && (!o.contexts.is_empty() || !o.slots.is_empty())
    {
        return Ok(DiffSide::Overrides(o.clone()));
    }
    match InputConfig::from_ron(text) {
        Ok(config) => Ok(DiffSide::Config(config)),
        Err(config_err) => match overrides {
            Ok(o) => Ok(DiffSide::Overrides(o)),
            Err(overrides_err) => Err(format!("{config_err}; {overrides_err}")),
        },
    }
}

/// `base` with `overrides` merged through `merge_overrides`. A context only the overrides name is
/// added empty first, so its bindings are compared rather than dropped.
fn apply_overrides(base: &InputConfig, overrides: &InputOverrides) -> InputConfig {
    let mut config = base.clone();
    for name in overrides.contexts.keys().chain(overrides.slots.keys()) {
        config
            .contexts
            .entry(name.clone())
            .or_insert_with(|| InputContext::new(0));
    }
    config.merge_overrides(overrides);
    config
}

/// The bindings each side produces. An overrides file diffed against a config is applied to
/// that config, so the diff shows what the overrides change and the overlaps they create with
/// bindings they leave alone. Two overrides files are each applied to an empty config.
fn resolve_sides(old: &DiffSide, new: &DiffSide) -> (InputConfig, InputConfig) {
    let empty = InputConfig::default();
    match (old, new) {
        (DiffSide::Config(old), DiffSide::Config(new)) => (old.clone(), new.clone()),
        (DiffSide::Config(old), DiffSide::Overrides(new)) => (old.clone(), apply_overrides(old, new)),
        (DiffSide::Overrides(old), DiffSide::Config(new)) => (apply_overrides(new, old), new.clone()),
        (DiffSide::Overrides(old), DiffSide::Overrides(new)) => {
            (apply_overrides(&empty, old), apply_overrides(&empty, new))
        }
    }
}

/// RON text of a trigger or modifier list; `None` when empty.
fn ron_list<T: serde::Serialize + std::fmt::Debug>(items: &[T]) -> Option<String> {
    (!items.is_empty()).then(|| {
        items
            .iter()
            .map(|item| ron::to_string(item).unwrap_or_else(|_| format!("{item:?}")))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// A comparable text of one binding: its source (by label in `layout`, by physical code
/// without one), prefixed by its chord modifier and followed by its other triggers and its
/// modifiers. A lone `Down` trigger is the default and reads as no trigger.
fn binding_text(bindings: &[Binding], binding: &Binding, layout: Option<KeyboardLayout>) -> String {
    let source = |input: &InputSource| match layout {
        Some(layout) if !source_keys(input).is_empty() => source_keys(input)
            .iter()
            .map(|key| {
                layout
                    .extended_key_label(&regia_input::KeyCode::new(key.as_str()))
                    .map_or_else(|| key.clone(), str::to_string)
            })
            .collect::<Vec<_>>()
            .join("/"),
        _ => source_ron(input),
    };
    let chord = binding.triggers.iter().find_map(|t| match t {
        Trigger::Chord(helper) => bindings
            .iter()
            .find(|b| &b.action == helper)
            .map(|b| source(&b.input)),
        _ => None,
    });
    let mut text = match chord {
        Some(modifier) => format!("{modifier} + {}", source(&binding.input)),
        None => source(&binding.input),
    };
    let mut triggers: Vec<&Trigger> = binding
        .triggers
        .iter()
        .filter(|t| !matches!(t, Trigger::Chord(_)))
        .collect();
    if matches!(triggers.as_slice(), [Trigger::Down]) {
        triggers.clear();
    }
    if let Some(list) = ron_list(&triggers) {
        text.push_str(&format!(" triggers {list}"));
    }
    if let Some(list) = ron_list(&binding.modifiers) {
        text.push_str(&format!(" modifiers {list}"));
    }
    text
}

/// `(context, action) → sorted binding texts`, chord helpers folded into their action.
fn binding_table(
    config: &InputConfig,
    layout: Option<KeyboardLayout>,
) -> BTreeMap<(String, String), Vec<String>> {
    let mut out: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (name, context) in &config.contexts {
        for binding in context.bindings.iter().filter(|b| !is_chord_helper(&b.action)) {
            out.entry((name.clone(), binding.action.clone()))
                .or_default()
                .push(binding_text(&context.bindings, binding, layout));
        }
    }
    for texts in out.values_mut() {
        texts.sort();
        texts.dedup();
    }
    out
}

fn duplicates(config: &InputConfig, side: &str) -> Vec<Value> {
    let policy = BindPolicy::default();
    let mut out = Vec::new();
    for name in config.contexts.keys() {
        for clash in context_clashes(config, name, &policy).unwrap_or_default() {
            out.push(json!({
                "file": side,
                "context": name,
                "first": clash.first,
                "second": clash.second,
                "shared": shared_inputs(&clash),
            }));
        }
    }
    out
}

fn parse_layouts(text: &str) -> Option<(KeyboardLayout, KeyboardLayout)> {
    let (from, to) = text.split_once(':')?;
    Some((
        KeyboardLayout::parse(from.trim())?,
        KeyboardLayout::parse(to.trim())?,
    ))
}

/// `regia input diff` as `(exit status, text, JSON document)`.
fn diff_status(args: &DiffArgs) -> (u8, String, Value) {
    const COMMAND: &str = "input diff";
    let layouts = match args.layout.as_deref().map(parse_layouts) {
        None => None,
        Some(Some(pair)) => Some(pair),
        Some(None) => {
            let names: Vec<&str> = KeyboardLayout::ALL.iter().map(|l| l.name()).collect();
            return refusal_output(
                COMMAND,
                &Refusal {
                    code: "input_diff_usage",
                    message: format!(
                        "--layout {:?} is not FROM:TO with presets from {}",
                        args.layout.as_deref().unwrap_or_default(),
                        names.join(", ")
                    ),
                },
            );
        }
    };
    let mut sides = Vec::new();
    for path in [&args.old, &args.new] {
        let text = match read_text(path, "input_diff_read") {
            Ok(text) => text,
            Err(refusal) => return refusal_output(COMMAND, &refusal),
        };
        match read_side(&text) {
            Ok(side) => sides.push(side),
            Err(e) => {
                return refusal_output(
                    COMMAND,
                    &Refusal {
                        code: "input_diff_parse",
                        message: format!("{}: {e}", path.display()),
                    },
                );
            }
        }
    }
    let [old_side, new_side] = [sides.remove(0), sides.remove(0)];
    let (old, new) = resolve_sides(&old_side, &new_side);
    let old_table = binding_table(&old, layouts.map(|(from, _)| from));
    let new_table = binding_table(&new, layouts.map(|(_, to)| to));
    let mut changed = Vec::new();
    let mut missing = Vec::new();
    let mut extra = Vec::new();
    for ((context, action), before) in &old_table {
        match new_table.get(&(context.clone(), action.clone())) {
            Some(after) if after != before => changed.push(json!({
                "context": context, "action": action, "old": before, "new": after,
            })),
            Some(_) => {}
            None => missing.push(json!({"context": context, "action": action, "old": before})),
        }
    }
    for ((context, action), after) in &new_table {
        if !old_table.contains_key(&(context.clone(), action.clone())) {
            extra.push(json!({"context": context, "action": action, "new": after}));
        }
    }
    let mut duplicate = duplicates(&old, "old");
    duplicate.extend(duplicates(&new, "new"));
    let ok = changed.is_empty() && missing.is_empty() && extra.is_empty() && duplicate.is_empty();
    let mut text = String::new();
    let list = |v: &Value| {
        v.as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" | "))
            .unwrap_or_default()
    };
    for c in &changed {
        text.push_str(&format!(
            "changed {}/{}: {} -> {}\n",
            c["context"].as_str().unwrap_or_default(),
            c["action"].as_str().unwrap_or_default(),
            list(&c["old"]),
            list(&c["new"])
        ));
    }
    for m in &missing {
        text.push_str(&format!(
            "missing {}/{} (only in old: {})\n",
            m["context"].as_str().unwrap_or_default(),
            m["action"].as_str().unwrap_or_default(),
            list(&m["old"])
        ));
    }
    for e in &extra {
        text.push_str(&format!(
            "extra {}/{} (only in new: {})\n",
            e["context"].as_str().unwrap_or_default(),
            e["action"].as_str().unwrap_or_default(),
            list(&e["new"])
        ));
    }
    for d in &duplicate {
        text.push_str(&format!(
            "duplicate in {}: {}/{} and {} share {}\n",
            d["file"].as_str().unwrap_or_default(),
            d["context"].as_str().unwrap_or_default(),
            d["first"].as_str().unwrap_or_default(),
            d["second"].as_str().unwrap_or_default(),
            list(&d["shared"])
        ));
    }
    text.push_str(&format!(
        "input diff: {} changed, {} missing, {} extra, {} duplicate\n",
        changed.len(),
        missing.len(),
        extra.len(),
        duplicate.len()
    ));
    let doc = json!({
        "command": COMMAND,
        "ok": ok,
        "old": {"file": args.old.display().to_string(), "kind": old_side.kind()},
        "new": {"file": args.new.display().to_string(), "kind": new_side.kind()},
        "layout": layouts.map(|(from, to)| json!({"from": from.name(), "to": to.name()})),
        "changed": changed,
        "missing": missing,
        "extra": extra,
        "duplicate": duplicate,
    });
    (u8::from(!ok), text, doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_input::{ActionKind, Modifier, RebindSlot};

    fn config() -> InputConfig {
        let mut config = InputConfig::new()
            .action("interact", ActionKind::Button)
            .action("board", ActionKind::Button)
            .action("jump", ActionKind::Button)
            .action("crouch", ActionKind::Button);
        config.contexts.insert(
            "Gameplay".into(),
            InputContext::new(0)
                .with_binding(Binding::new("interact", InputSource::key("KeyE")))
                .with_binding(Binding::new("board", InputSource::key("KeyE")))
                .with_binding(Binding::new("jump", InputSource::key("Space")))
                .with_binding(Binding::new("crouch", InputSource::key("ControlLeft"))),
        );
        config
    }

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).expect("write fixture");
        path
    }

    fn lint(path: &Path, allow: &[&str], optional: &[&str]) -> (u8, Value) {
        let (status, _, doc) = lint_status(&LintArgs {
            config: path.to_path_buf(),
            allow_shared: allow.iter().map(|s| (*s).to_string()).collect(),
            optional: optional.iter().map(|s| (*s).to_string()).collect(),
            json: true,
        });
        (status, doc)
    }

    fn codes(doc: &Value) -> Vec<String> {
        doc["findings"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|f| f["code"].as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn input_lint_duplicate_key_same_context() {
        let dir = regia_test_utils::unique_temp_dir("input-lint-dup");
        let path = write(&dir, "input.ron", &config().to_ron());
        let (status, doc) = lint(&path, &[], &[]);
        assert_eq!(status, 1, "{doc}");
        assert_eq!(codes(&doc), ["duplicate_key"], "{doc}");
        let finding = &doc["findings"][0];
        assert_eq!(finding["context"], "Gameplay");
        assert_eq!(finding["first"], "board");
        assert_eq!(finding["second"], "interact");
        assert_eq!(finding["shared"], json!(["KeyE"]));

        // The same key in two contexts is no clash: contexts are evaluated as separate units.
        let mut split = config();
        split
            .contexts
            .get_mut("Gameplay")
            .expect("context")
            .bindings
            .remove(1);
        split.contexts.insert(
            "Vehicle".into(),
            InputContext::new(1).with_binding(Binding::new("board", InputSource::key("KeyE"))),
        );
        let path = write(&dir, "split.ron", &split.to_ron());
        let (status, doc) = lint(&path, &[], &[]);
        assert_eq!((status, codes(&doc)), (0, Vec::<String>::new()), "{doc}");

        // A chorded binding clashes only with the same chord, as in plan_bind.
        let mut chorded = config();
        let ctx = chorded.contexts.get_mut("Gameplay").expect("context");
        ctx.bindings[1] = Binding::new("board", InputSource::key("KeyE"))
            .with_trigger(Trigger::Chord("board.chord".into()));
        ctx.bindings
            .push(Binding::new("board.chord", InputSource::key("ShiftLeft")));
        chorded.actions.insert("board.chord".into(), ActionKind::Button);
        let path = write(&dir, "chord.ron", &chorded.to_ron());
        let (status, doc) = lint(&path, &[], &[]);
        assert_eq!((status, codes(&doc)), (0, Vec::<String>::new()), "{doc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn input_lint_allows_declared_shared_pair() {
        let dir = regia_test_utils::unique_temp_dir("input-lint-allow");
        let path = write(&dir, "input.ron", &config().to_ron());
        for allow in [
            "Gameplay:KeyE:interact,board",
            "Gameplay:e:board,interact",
            "Gameplay:*:board,interact",
        ] {
            let (status, doc) = lint(&path, &[allow], &[]);
            assert_eq!(status, 0, "{allow}: {doc}");
            assert_eq!(doc["ok"], true);
        }
        // The allowance names the key, the context and the pair: any other one still reports.
        for allow in [
            "Gameplay:KeyQ:interact,board",
            "Menu:KeyE:interact,board",
            "Gameplay:KeyE:interact,jump",
        ] {
            let (status, doc) = lint(&path, &[allow], &[]);
            assert_eq!(
                (status, codes(&doc)),
                (1, vec!["duplicate_key".to_string()]),
                "{allow}: {doc}"
            );
        }
        let (status, doc) = lint(&path, &["Gameplay:KeyE"], &[]);
        assert_eq!(status, 2);
        assert_eq!(doc["error"]["code"], "input_lint_usage");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn input_lint_unbound_required_action() {
        let dir = regia_test_utils::unique_temp_dir("input-lint-unbound");
        let mut config = config().action("dodge", ActionKind::Button);
        config.actions.insert("board.chord".into(), ActionKind::Button);
        let path = write(&dir, "input.ron", &config.to_ron());
        let (status, doc) = lint(&path, &["Gameplay:*:board,interact"], &[]);
        assert_eq!(status, 1, "{doc}");
        assert_eq!(
            codes(&doc),
            ["unbound_action"],
            "a chord helper is not required: {doc}"
        );
        assert_eq!(doc["findings"][0]["action"], "dodge");
        let (status, doc) = lint(&path, &["Gameplay:*:board,interact"], &["dodge"]);
        assert_eq!(status, 0, "{doc}");

        // A binding of an action the config does not declare is reported too.
        let mut undeclared = InputConfig::from_ron(&config.to_ron()).expect("round trip");
        undeclared.actions.remove("jump");
        let path = write(&dir, "undeclared.ron", &undeclared.to_ron());
        let (_, doc) = lint(&path, &["Gameplay:*:board,interact"], &["dodge"]);
        assert_eq!(codes(&doc), ["undeclared_action"], "{doc}");

        let (status, doc) = lint(&dir.join("absent.ron"), &[], &[]);
        assert_eq!(
            (status, doc["error"]["code"].as_str()),
            (2, Some("input_lint_read"))
        );
        let bad = write(&dir, "bad.ron", "(contexts: 3)");
        let (status, doc) = lint(&bad, &[], &[]);
        assert_eq!(
            (status, doc["error"]["code"].as_str()),
            (2, Some("input_lint_parse"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn input_lint_layout_label_findings() {
        let dir = regia_test_utils::unique_temp_dir("input-lint-layout");
        let mut config = InputConfig::new()
            .action("left", ActionKind::Button)
            .action("right", ActionKind::Button);
        config.contexts.insert(
            "Gameplay".into(),
            InputContext::new(0)
                .with_binding(Binding::new("left", InputSource::key("KeyB")))
                .with_binding(Binding::new("right", InputSource::key("IntlBackslash"))),
        );
        let path = write(&dir, "input.ron", &config.to_ron());
        let (_, doc) = lint(&path, &[], &[]);
        let clash = doc["findings"]
            .as_array()
            .and_then(|a| {
                a.iter()
                    .find(|f| f["code"] == "layout_label_clash" && f["layout"] == "colemak_dh")
            })
            .cloned();
        let clash = clash.unwrap_or_else(|| panic!("Colemak-DH prints Z on both keys: {doc}"));
        assert_eq!(clash["label"], "Z");
        assert_eq!(clash["actions"], json!(["left", "right"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn diff(old: &Path, new: &Path, layout: Option<&str>) -> (u8, Value) {
        let (status, _, doc) = diff_status(&DiffArgs {
            old: old.to_path_buf(),
            new: new.to_path_buf(),
            layout: layout.map(str::to_string),
            json: true,
        });
        (status, doc)
    }

    #[test]
    fn input_diff_changed_missing_extra_duplicate() {
        let dir = regia_test_utils::unique_temp_dir("input-diff");
        let mut old = config();
        old.contexts
            .get_mut("Gameplay")
            .expect("context")
            .bindings
            .retain(|b| b.action != "board");
        let mut new = old.clone();
        let ctx = new.contexts.get_mut("Gameplay").expect("context");
        ctx.bindings.retain(|b| b.action != "crouch");
        ctx.bindings[1] = Binding::new("jump", InputSource::key("KeyJ"));
        ctx.bindings.push(Binding::new("board", InputSource::key("KeyE")));
        let old_path = write(&dir, "old.ron", &old.to_ron());
        let new_path = write(&dir, "new.ron", &new.to_ron());
        let (status, doc) = diff(&old_path, &new_path, None);
        assert_eq!(status, 1, "{doc}");
        assert_eq!(doc["old"]["kind"], "config");
        assert_eq!(
            doc["changed"],
            json!([{"context": "Gameplay", "action": "jump",
            "old": ["Key(\"Space\")"], "new": ["Key(\"KeyJ\")"]}])
        );
        assert_eq!(
            doc["missing"],
            json!([{"context": "Gameplay", "action": "crouch",
            "old": ["Key(\"ControlLeft\")"]}])
        );
        assert_eq!(
            doc["extra"],
            json!([{"context": "Gameplay", "action": "board",
            "new": ["Key(\"KeyE\")"]}])
        );
        assert_eq!(
            doc["duplicate"],
            json!([{"file": "new", "context": "Gameplay",
            "first": "board", "second": "interact", "shared": ["KeyE"]}])
        );

        let (status, doc) = diff(&old_path, &old_path, None);
        assert_eq!((status, doc["ok"].as_bool()), (0, Some(true)), "{doc}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn input_diff_applies_overrides_to_the_config() {
        let dir = regia_test_utils::unique_temp_dir("input-diff-overrides");
        // Defaults: interact KeyE, jump Space, crouch ControlLeft, and a Shift chord helper.
        let mut defaults = config();
        let ctx = defaults.contexts.get_mut("Gameplay").expect("context");
        ctx.bindings.retain(|b| b.action != "board");
        ctx.bindings
            .push(Binding::new("jump.chord", InputSource::key("ShiftLeft")));
        defaults.actions.insert("jump.chord".into(), ActionKind::Button);
        let defaults_path = write(&dir, "defaults.ron", &defaults.to_ron());

        // Saved rebinds: a chorded jump, crouch onto the key interact already uses, and a context
        // the defaults do not have.
        let mut overrides = InputOverrides::default();
        overrides.set(
            "Gameplay",
            "jump",
            Binding::new("jump", InputSource::key("KeyJ")).with_trigger(Trigger::Chord("jump.chord".into())),
        );
        overrides.set_slot(
            "Gameplay",
            "crouch",
            RebindSlot::KeyboardMouse,
            vec![Binding::new("crouch", InputSource::key("KeyE"))],
        );
        overrides.set("Vehicle", "horn", Binding::new("horn", InputSource::key("KeyH")));
        let over_path = write(&dir, "overrides.ron", &overrides.to_ron());

        // The rebinds are applied to the defaults: only what they change is reported, the chord
        // reads its modifier from the defaults' helper, and the rebind's collision with a default
        // binding the overrides file does not mention is found.
        let (status, doc) = diff(&defaults_path, &over_path, None);
        assert_eq!(status, 1, "{doc}");
        assert_eq!(doc["old"]["kind"], "config");
        assert_eq!(doc["new"]["kind"], "overrides");
        assert_eq!(
            doc["changed"],
            json!([
                {"context": "Gameplay", "action": "crouch",
                    "old": ["Key(\"ControlLeft\")"], "new": ["Key(\"KeyE\")"]},
                {"context": "Gameplay", "action": "jump",
                    "old": ["Key(\"Space\")"], "new": ["Key(\"ShiftLeft\") + Key(\"KeyJ\")"]},
            ]),
            "{doc}"
        );
        assert_eq!(doc["missing"], json!([]), "{doc}");
        assert_eq!(
            doc["extra"],
            json!([{"context": "Vehicle", "action": "horn", "new": ["Key(\"KeyH\")"]}])
        );
        assert_eq!(
            doc["duplicate"],
            json!([{"file": "new", "context": "Gameplay", "first": "crouch", "second": "interact",
                "shared": ["KeyE"]}])
        );

        // With the overrides as the old side they are applied to the new config.
        let (_, doc) = diff(&over_path, &defaults_path, None);
        assert_eq!(doc["old"]["kind"], "overrides");
        assert_eq!(doc["changed"][0]["old"], json!(["Key(\"KeyE\")"]), "{doc}");
        assert_eq!(doc["changed"][0]["new"], json!(["Key(\"ControlLeft\")"]), "{doc}");
        assert_eq!(doc["missing"][0]["action"], "horn", "{doc}");
        assert_eq!(doc["extra"], json!([]), "{doc}");

        // Two override files are compared as the bindings each produces on its own.
        let mut other = InputOverrides::default();
        other.set("Gameplay", "jump", Binding::new("jump", InputSource::key("KeyK")));
        let other_path = write(&dir, "other.ron", &other.to_ron());
        let (_, doc) = diff(&over_path, &other_path, None);
        assert_eq!(doc["changed"][0]["action"], "jump", "{doc}");
        assert_eq!(
            doc["missing"].as_array().map(Vec::len),
            Some(2),
            "crouch and horn: {doc}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn input_diff_reports_trigger_and_modifier_changes() {
        let dir = regia_test_utils::unique_temp_dir("input-diff-triggers");
        let mut old = InputConfig::new().action("jump", ActionKind::Button);
        old.contexts.insert(
            "Gameplay".into(),
            InputContext::new(0).with_binding(Binding::new("jump", InputSource::key("Space"))),
        );
        let old_path = write(&dir, "old.ron", &old.to_ron());
        let with = |binding: Binding| {
            let mut config = old.clone();
            config.contexts.get_mut("Gameplay").expect("context").bindings[0] = binding;
            config
        };

        // Same key, now a hold: a different binding.
        let hold = with(Binding::new("jump", InputSource::key("Space")).with_trigger(Trigger::Hold(0.5)));
        let hold_path = write(&dir, "hold.ron", &hold.to_ron());
        let (status, doc) = diff(&old_path, &hold_path, None);
        assert_eq!(status, 1, "{doc}");
        assert_eq!(doc["changed"][0]["old"], json!(["Key(\"Space\")"]));
        assert_eq!(
            doc["changed"][0]["new"],
            json!(["Key(\"Space\") triggers Hold(0.5)"])
        );

        // Same key, now negated: a different binding.
        let negated = with(
            Binding::new("jump", InputSource::key("Space")).with_modifier(Modifier::Negate {
                x: true,
                y: false,
                z: false,
            }),
        );
        let negated_path = write(&dir, "negated.ron", &negated.to_ron());
        let (status, doc) = diff(&old_path, &negated_path, None);
        assert_eq!(status, 1, "{doc}");
        assert_eq!(
            doc["changed"][0]["new"][0]
                .as_str()
                .map(|s| s.starts_with("Key(\"Space\") modifiers Negate")),
            Some(true),
            "{doc}"
        );

        // An explicit `Down` is the default trigger: no change.
        let down = with(Binding::new("jump", InputSource::key("Space")).with_trigger(Trigger::Down));
        let down_path = write(&dir, "down.ron", &down.to_ron());
        let (status, doc) = diff(&old_path, &down_path, None);
        assert_eq!(status, 0, "{doc}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn input_diff_layout_compares_labels() {
        let dir = regia_test_utils::unique_temp_dir("input-diff-layout");
        let mut qwerty = InputConfig::new().action("fire", ActionKind::Button);
        qwerty.contexts.insert(
            "Gameplay".into(),
            InputContext::new(0).with_binding(Binding::new("fire", InputSource::key("KeyF"))),
        );
        // Colemak prints F on the physical E key.
        let mut colemak = qwerty.clone();
        colemak.contexts.get_mut("Gameplay").expect("context").bindings[0] =
            Binding::new("fire", InputSource::key("KeyE"));
        let a = write(&dir, "qwerty.ron", &qwerty.to_ron());
        let b = write(&dir, "colemak.ron", &colemak.to_ron());
        let (status, doc) = diff(&a, &b, None);
        assert_eq!(status, 1, "physical positions differ: {doc}");
        let (status, doc) = diff(&a, &b, Some("qwerty:colemak"));
        assert_eq!(status, 0, "both print F: {doc}");
        let (status, doc) = diff(&a, &b, Some("qwerty:dvorak"));
        assert_eq!(
            (status, doc["error"]["code"].as_str()),
            (2, Some("input_diff_usage"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
