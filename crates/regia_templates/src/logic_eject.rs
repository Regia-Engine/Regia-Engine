// SPDX-License-Identifier: MPL-2.0
//! The generator behind `regia logic eject` (spec 143 § 4.5, ADR-15359): one compiled logic graph in,
//! the source text of one Rust module out.
//!
//! The module it writes holds each rule's condition and action steps as plain functions, and a
//! `LogicProgram` that dispatches to them. Scheduling (events, timers, watches, cooldowns, chains,
//! authority) is not written out: [`regia_ai::LogicGraph`] runs the program through the same tick as the
//! interpreter, so the two cannot drift apart there.
//!
//! The text is built from user strings (rule names, descriptions, keys, event names, task paths).
//! Each of them reaches the output through exactly one of three writers: `mangle` (an identifier),
//! `string_literal` (a string literal) or `doc_user` (a line doc comment). Nothing else copies user
//! text, so no input can end a comment or a literal and continue as code.
//!
//! The layout is the generator's own and equals what `rustfmt` writes with the workspace settings, so
//! eject needs no formatter: a statement holding user strings stays within `INLINE_WIDTH` columns
//! (longer strings move into constants), which keeps every call and method chain on one line.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use regia_ai::LogicGraph;
use regia_ai::blackboard::BbValue;
use regia_ai::logic::LogicEvent;
use regia_ai::logic::compiled::{
    CompiledAction as CAction, CompiledBinding as CBinding, CompiledCondition as CCond, CompiledLogicGraph,
};
use regia_ai::logic::ejected::{LogicScope as Scope, LogicSetOp as SetOp};
use regia_ai::logic::rule_sentence;
use regia_ai::state_tree::{CompareOp, Condition, Literal};
use regia_ai::task::{EjectCall, EjectResult, TaskEject};
use regia_ai::tree::BtTaskRegistry;

/// Version of the generated source contract, independent of the graph asset format.
pub const GENERATOR_VERSION: u32 = 1;

/// The module an ejected module imports whole.
const PRELUDE: &str = "regia_ai::logic::ejected";
/// The widest line of a statement that holds user strings inline. `rustfmt` keeps call arguments and
/// method chains on one line up to 66 columns of their own text; a line of at most 70 columns cannot
/// hold more than that.
const INLINE_WIDTH: usize = 70;
/// The longest user string written inline in a statement.
const INLINE_CHARS: usize = 20;
/// The width a hoisted string takes in a statement (the name of its constant).
const HOISTED_WIDTH: usize = 6;
/// The longest base name of a rule's functions: with a collision suffix and the widest parameter list
/// the signature still fits the line.
const NAME_CHARS: usize = 20;
/// Where doc text wraps.
const DOC_WIDTH: usize = 100;
/// The widest constant line left to `rustfmt`; a wider one carries `#[rustfmt::skip]`.
const CONST_WIDTH: usize = 100;
/// The longest function or conversion path of an eject descriptor.
const PATH_CHARS: usize = 40;
/// The most arguments of a mapped call (after the world).
const CALL_ARGS: usize = 6;
/// The most operands joined by `&&` or `||` in one statement.
const JOIN_OPERANDS: usize = 8;

/// Options of [`eject_logic_graph`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EjectOptions {
    /// Where the graph came from (its project path, for example), named in the module's header.
    /// Empty leaves it out.
    pub label: String,
}

/// One action of an ejected module that still runs through its registered task: the module holds the
/// boxed task and ticks it, so the task's path must be registered where the module's graph is built.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectByPath {
    /// The rule, by declaration index.
    pub rule: usize,
    /// The action, by its index in the rule.
    pub action: usize,
    /// The task's registered path.
    pub task: String,
}

/// What [`eject_logic_graph`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EjectedModule {
    /// The text of the Rust module. Its one public item is
    /// `pub fn graph(registry: &BtTaskRegistry) -> Result<LogicGraph, LogicGraphError>`.
    pub source: String,
    /// The actions that run through their registered task, in rule then action order.
    pub by_path: Vec<EjectByPath>,
}

/// Why a graph cannot be ejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EjectError {
    /// The graph already runs a program: only a graph compiled from a definition can be ejected.
    #[error("the graph already runs an ejected program")]
    AlreadyEjected,
    /// A task's eject descriptor cannot be written as one call.
    #[error("the eject descriptor of {task} is not usable: {detail}")]
    BadDescriptor {
        /// The task's registered path.
        task: String,
        /// What is wrong with the descriptor.
        detail: String,
    },
    /// The compiled graph holds a form the generator has no text for.
    #[error("rule {rule}, action {action}: {detail}")]
    Unsupported {
        /// The rule, by declaration index.
        rule: usize,
        /// The action, by its index in the rule.
        action: usize,
        /// The form.
        detail: String,
    },
}

/// Writes the Rust module that runs `graph` without the interpreter (spec 143 § 4.5).
///
/// A pure function of its arguments: no file, clock or environment is read, and the same graph gives
/// the same bytes. `registry` supplies the task documentation: a task whose [`TaskEject::Call`]
/// descriptor names a function becomes a direct call of it, every other task is listed in
/// [`EjectedModule::by_path`] and keeps running through its registered path.
pub fn eject_logic_graph(
    graph: &LogicGraph,
    registry: &BtTaskRegistry,
    options: &EjectOptions,
) -> Result<EjectedModule, EjectError> {
    let graph = graph.compiled_view().ok_or(EjectError::AlreadyEjected)?;
    let def = &graph.def;
    let names = rule_names(&graph);
    let mut by_path = Vec::new();
    let mut rule_tasks = vec![false; graph.rules.len()];
    for (ri, rule) in graph.rules.iter().enumerate() {
        for (ai, slot) in rule.actions.iter().enumerate() {
            if !matches!(slot.action, CAction::Task { .. }) {
                continue;
            }
            match mapped_call(registry, &slot.path) {
                Some(call) => check_call(&slot.path, call)?,
                None => {
                    rule_tasks[ri] = true;
                    by_path.push(EjectByPath {
                        rule: ri,
                        action: ai,
                        task: slot.path.clone(),
                    });
                }
            }
        }
    }
    let has_tasks = !by_path.is_empty();

    let mut strings = Strings::default();
    let mut floats = false;
    let mut out = Out::default();

    // The builder: the graph's declarations and events, in the definition's order.
    let mut build: Vec<Stmt> = Vec::new();
    if !def.description.is_empty() {
        build.push(
            Stmt::new(1)
                .code("def.description(")
                .text(&def.description)
                .code(");"),
        );
    }
    for local in &def.locals {
        let stmt = Stmt::new(1).code("def.local(").text(&local.name).code(", ");
        build.push(stmt.literal(&local.default, &mut floats).code(");"));
    }
    for board in &def.world {
        build.push(Stmt::new(1).code("def.world_board(").text(board).code(");"));
    }
    for var in &def.entity_vars {
        let stmt = Stmt::new(1).code("def.entity_var(").text(&var.name).code(", ");
        build.push(stmt.literal(&var.default, &mut floats).code(");"));
    }
    for var in &def.world_vars {
        let stmt = Stmt::new(1)
            .code("def.world_var(")
            .text(&var.board)
            .code(", ")
            .text(&var.name)
            .code(", ");
        build.push(stmt.literal(&var.default, &mut floats).code(");"));
    }
    if graph.uses_event {
        build.push(Stmt::new(1).code("def.reads_event();"));
    }
    for rule in &def.rules {
        let name = rule.name.as_str();
        build.push(match &rule.event {
            LogicEvent::Start => Stmt::new(1).code("def.on_start(").text(name).code(");"),
            LogicEvent::Timer {
                every_ticks,
                jitter_ticks,
            } => Stmt::new(1)
                .code("def.on_timer(")
                .text(name)
                .code(format!(", {every_ticks}u32, {jitter_ticks}u32);")),
            LogicEvent::BlackboardChanged { key } => Stmt::new(1)
                .code("def.on_changed(")
                .text(name)
                .code(", ")
                .text(key)
                .code(");"),
            LogicEvent::EntityEvent(event) => Stmt::new(1)
                .code("def.on_event(")
                .text(name)
                .code(", ")
                .text(event)
                .code(");"),
            LogicEvent::OnSequenceMarker { sequence, marker } => Stmt::new(1)
                .code("def.on_sequence_marker(")
                .text(name)
                .code(", ")
                .text(sequence)
                .code(", ")
                .text(marker)
                .code(");"),
            LogicEvent::OnNetMessage { message } => Stmt::new(1)
                .code("def.on_net_message(")
                .text(name)
                .code(", ")
                .text(message)
                .code(");"),
            LogicEvent::InputAction { action } => Stmt::new(1)
                .code("def.on_input_action(")
                .text(name)
                .code(", ")
                .text(action)
                .code(");"),
        });
        if rule.priority != 0 {
            build.push(Stmt::new(1).code(format!("def.priority({}i32);", rule.priority)));
        }
        if rule.cooldown_ticks != 0 {
            build.push(Stmt::new(1).code(format!("def.cooldown({}u32);", rule.cooldown_ticks)));
        }
        for action in &rule.actions {
            build.push(Stmt::new(1).code("def.action(").text(&action.task).code(");"));
        }
    }

    for line in doc_fixed(
        "Builds the graph: the declarations and events of the source graph, with the rule bodies of this \
         module as its program. The result goes where the entity's `LogicGraph` component goes; `registry` \
         must hold every task the module still runs by path.",
    ) {
        out.doc("///", 0, &line);
    }
    out.line(
        0,
        "pub fn graph(registry: &BtTaskRegistry) -> Result<LogicGraph, LogicGraphError> {",
    );
    let binding = if build.is_empty() {
        "let def"
    } else {
        "let mut def"
    };
    out.line(1, &format!("{binding} = LogicProgramDef::new({}u64);", def.seed));
    for stmt in build {
        strings.write(&mut out, stmt);
    }
    if has_tasks {
        out.line(1, "let program = Program::new(registry)?;");
        out.line(1, "def.build(registry, Box::new(program))");
    } else {
        out.line(1, "def.build(registry, Box::new(Program))");
    }
    out.line(0, "}");
    out.blank();

    // The program: the dispatch from rule and action indices to the functions below.
    out.doc(
        "///",
        0,
        "The rule bodies of the graph, by rule and action index.",
    );
    if has_tasks {
        out.line(0, "struct Program {");
        out.line(1, "tasks: LogicTasks,");
        out.line(0, "}");
        out.blank();
        out.line(0, "impl Program {");
        out.line(
            1,
            "fn new(registry: &BtTaskRegistry) -> Result<Self, LogicGraphError> {",
        );
        out.line(2, "let mut tasks = LogicTasks::new();");
        for item in &by_path {
            let stmt = Stmt::new(2)
                .code(format!("tasks.add(registry, {}, ", item.rule))
                .text(&def.rules[item.rule].name)
                .code(format!(", {}, ", item.action))
                .text(&item.task)
                .code(")?;");
            strings.write(&mut out, stmt);
        }
        out.line(2, "Ok(Self { tasks })");
        out.line(1, "}");
        out.line(0, "}");
    } else {
        out.line(0, "struct Program;");
    }
    out.blank();
    out.line(0, "impl LogicProgram for Program {");
    if graph.rules.is_empty() {
        out.line(
            1,
            "fn condition(&self, _rule: usize, _s: &LogicScopes<'_>) -> bool {",
        );
        out.line(2, "false");
        out.line(1, "}");
    } else {
        out.line(
            1,
            "fn condition(&self, rule: usize, s: &LogicScopes<'_>) -> bool {",
        );
        out.line(2, "match rule {");
        for (ri, name) in names.iter().enumerate() {
            out.line(3, &format!("{ri} => {name}_when(s),"));
        }
        out.line(3, "_ => false,");
        out.line(2, "}");
        out.line(1, "}");
    }
    out.blank();
    if graph.rules.iter().all(|r| r.actions.is_empty()) {
        out.line(
            1,
            "fn step(&mut self, _rule: usize, _action: usize, _step: &mut LogicStep<'_>) -> StepResult {",
        );
        out.line(2, "Ok(BtStatus::Failure)");
        out.line(1, "}");
    } else {
        out.line(
            1,
            "fn step(&mut self, rule: usize, action: usize, step: &mut LogicStep<'_>) -> StepResult {",
        );
        out.line(2, "match rule {");
        for (ri, name) in names.iter().enumerate() {
            if graph.rules[ri].actions.is_empty() {
                continue;
            }
            if rule_tasks[ri] {
                out.line(3, &format!("{ri} => {name}(&mut self.tasks, action, step),"));
            } else {
                out.line(3, &format!("{ri} => {name}(action, step),"));
            }
        }
        out.line(3, "_ => Ok(BtStatus::Failure),");
        out.line(2, "}");
        out.line(1, "}");
    }
    if has_tasks {
        out.blank();
        out.line(
            1,
            "fn reset(&mut self, rule: usize, action: usize, ctx: &mut BtContext<'_>) {",
        );
        out.line(2, "self.tasks.reset(rule, action, ctx);");
        out.line(1, "}");
        out.blank();
        out.line(
            1,
            "fn task_instance(&mut self, rule: usize, action: usize) -> Option<&mut Box<dyn BtTask>> {",
        );
        out.line(2, "self.tasks.get_mut(rule, action)");
        out.line(1, "}");
    }
    out.line(0, "}");

    // One condition function per rule, then its action functions.
    for (ri, rule) in graph.rules.iter().enumerate() {
        let name = &names[ri];
        let rule_def = &def.rules[ri];
        out.blank();
        for line in doc_user(&format!("Rule {ri}: {}", rule_def.name)) {
            out.doc("///", 0, &line);
        }
        let sentence = rule_sentence(rule_def, |path| registry.doc(path));
        let sentence = doc_user(&sentence.replace("**", "").replace('`', ""));
        if !sentence.is_empty() {
            out.doc("///", 0, "");
            for line in sentence {
                out.doc("///", 0, &line);
            }
        }
        let cond = fold(&rule.cond);
        let mut lets = Vec::new();
        let tail = cond_tail(&cond, &mut lets, &mut 0, &mut floats);
        let scopes = if matches!(cond, Cond::Const(_)) { "_s" } else { "s" };
        out.line(
            0,
            &format!("fn {name}_when({scopes}: &LogicScopes<'_>) -> bool {{"),
        );
        for stmt in lets {
            strings.write(&mut out, stmt);
        }
        strings.write(&mut out, tail);
        out.line(0, "}");

        if rule.actions.is_empty() {
            continue;
        }
        let tasks_param = if rule_tasks[ri] {
            "tasks: &mut LogicTasks, "
        } else {
            ""
        };
        out.blank();
        out.doc(
            "///",
            0,
            &format!("Runs one action of rule {ri}, by its index in the rule."),
        );
        out.line(
            0,
            &format!("fn {name}({tasks_param}action: usize, step: &mut LogicStep<'_>) -> StepResult {{"),
        );
        out.line(1, "match action {");
        for (ai, slot) in rule.actions.iter().enumerate() {
            let by_path =
                matches!(slot.action, CAction::Task { .. }) && mapped_call(registry, &slot.path).is_none();
            let args = if by_path { "tasks, step" } else { "step" };
            out.line(2, &format!("{ai} => {name}_{ai}({args}),"));
        }
        out.line(2, "_ => Ok(BtStatus::Failure),");
        out.line(1, "}");
        out.line(0, "}");

        for (ai, slot) in rule.actions.iter().enumerate() {
            let call = mapped_call(registry, &slot.path);
            let by_path = matches!(slot.action, CAction::Task { .. }) && call.is_none();
            let tasks_param = if by_path { "tasks: &mut LogicTasks, " } else { "" };
            out.blank();
            for line in doc_user(&format!("Rule {ri}, action {ai}: {}", slot.path)) {
                out.doc("///", 0, &line);
            }
            out.line(
                0,
                &format!("fn {name}_{ai}({tasks_param}step: &mut LogicStep<'_>) -> StepResult {{"),
            );
            let unsupported = |detail: &str| EjectError::Unsupported {
                rule: ri,
                action: ai,
                detail: detail.to_string(),
            };
            let mut body = Vec::new();
            match &slot.action {
                CAction::Set {
                    key,
                    fixed,
                    op,
                    value,
                } => {
                    match (fixed, key) {
                        (Some((scope, bare)), CBinding::Literal(BbValue::String(path))) => body.push(
                            Stmt::new(1)
                                .code(format!("let key = LogicKey::new({}, ", scope_expr(*scope)))
                                .text(bare)
                                .code(", ")
                                .text(path)
                                .code(");"),
                        ),
                        (_, CBinding::Ref(scope, bare, _)) => body.push(
                            Stmt::new(1)
                                .code(format!("let key = step.key_from({}, ", scope_expr(*scope)))
                                .text(bare)
                                .code(")?;"),
                        ),
                        _ => return Err(unsupported("a set key that is neither a string nor a reference")),
                    }
                    let op = match op {
                        SetOp::Set => "LogicSetOp::Set",
                        SetOp::Increment => "LogicSetOp::Increment",
                        SetOp::Append => "LogicSetOp::Append",
                    };
                    let value = match value {
                        None => "None",
                        Some(CBinding::Literal(literal)) => {
                            let stmt = Stmt::new(1).code("let value = ");
                            let stmt = stmt.value(literal, &mut floats).ok_or_else(|| {
                                unsupported("a literal that is not a bool, number or string")
                            })?;
                            body.push(stmt.code(";"));
                            "Some(&value)"
                        }
                        Some(CBinding::Ref(scope, bare, _)) => {
                            body.push(
                                Stmt::new(1)
                                    .code(format!("let value = step.read({}, ", scope_expr(*scope)))
                                    .text(bare)
                                    .code(")?;"),
                            );
                            "Some(&value)"
                        }
                    };
                    body.push(Stmt::new(1).code(format!("step.set(&key, {op}, {value})")));
                }
                CAction::Emit { event, target } => {
                    let named = match event {
                        CBinding::Literal(BbValue::String(event)) if !event.is_empty() => Some(event),
                        CBinding::Ref(scope, bare, _) => {
                            body.push(
                                Stmt::new(1)
                                    .code(format!("let name = step.event_name({}, ", scope_expr(*scope)))
                                    .text(bare)
                                    .code(")?;"),
                            );
                            None
                        }
                        CBinding::Literal(_) => {
                            return Err(unsupported("an event name that is not a non-empty string"));
                        }
                    };
                    body.push(target_stmt(target.as_ref()).ok_or_else(|| unsupported("a literal target"))?);
                    body.push(match named {
                        Some(event) => Stmt::new(1).code("step.emit(").text(event).code(", to)"),
                        None => Stmt::new(1).code("step.emit(&name, to)"),
                    });
                }
                CAction::Toggle { enable, target } => {
                    body.push(target_stmt(target.as_ref()).ok_or_else(|| unsupported("a literal target"))?);
                    body.push(Stmt::new(1).code(format!("step.enable(to, {enable})")));
                }
                CAction::Task { set, .. } => {
                    for (param, binding) in set {
                        let stmt = match binding {
                            CBinding::Literal(BbValue::Bool(v)) => Stmt::new(1)
                                .code("step.param_bool(")
                                .text(param)
                                .code(format!(", {v});")),
                            CBinding::Literal(BbValue::Int(v)) => Stmt::new(1)
                                .code("step.param_int(")
                                .text(param)
                                .code(format!(", {v}i64);")),
                            CBinding::Literal(BbValue::Float(v)) => {
                                floats = true;
                                Stmt::new(1)
                                    .code("step.param_float(")
                                    .text(param)
                                    .code(format!(", {});", float(*v)))
                            }
                            CBinding::Literal(BbValue::String(v)) => Stmt::new(1)
                                .code("step.param_text(")
                                .text(param)
                                .code(", ")
                                .text(v)
                                .code(");"),
                            CBinding::Literal(_) => {
                                return Err(unsupported("a literal that is not a bool, number or string"));
                            }
                            CBinding::Ref(scope, bare, _) => Stmt::new(1)
                                .code("step.param_ref(")
                                .text(param)
                                .code(format!(", {}, ", scope_expr(*scope)))
                                .text(bare)
                                .code(")?;"),
                        };
                        body.push(stmt);
                    }
                    match call {
                        Some(call) => {
                            if !set.is_empty() {
                                body.push(Stmt::new(1).code("step.publish();"));
                            }
                            call_stmts(call, &mut body);
                        }
                        None => body.push(Stmt::new(1).code(format!("step.run_task(tasks, {ri}, {ai})"))),
                    }
                }
            }
            for stmt in body {
                strings.write(&mut out, stmt);
            }
            out.line(0, "}");
        }
    }

    // The header and the hoisted strings come first in the file; both are known only now.
    let mut head = Out::default();
    head.doc(
        "//!",
        0,
        &format!("Regia logic eject generator version {GENERATOR_VERSION}."),
    );
    head.doc("//!", 0, "");
    if options.label.is_empty() {
        head.doc("//!", 0, "A logic graph ejected to Rust (spec 143, section 4.5).");
    } else {
        for line in doc_user(&format!("The logic graph {} ejected to Rust.", options.label)) {
            head.doc("//!", 0, &line);
        }
    }
    let description = doc_user(&def.description);
    if !description.is_empty() {
        head.doc("//!", 0, "");
        for line in description {
            head.doc("//!", 0, &line);
        }
    }
    head.doc("//!", 0, "");
    for line in doc_fixed(
        "`graph` builds the same graph with the functions of this module as its rule bodies. Events, timers, \
         watches, cooldowns and action chains keep running in the engine's logic tick, so the module behaves \
         as the graph did, step for step.",
    ) {
        head.doc("//!", 0, &line);
    }
    if has_tasks {
        head.doc("//!", 0, "");
        let count = by_path.len();
        let text = if count == 1 {
            "One action still runs through its registered task (the `tasks.add` line of `Program::new`); \
             the others are direct calls."
                .to_string()
        } else {
            format!(
                "{count} actions still run through their registered tasks (the `tasks.add` lines of \
                 `Program::new`); the others are direct calls."
            )
        };
        for line in doc_fixed(&text) {
            head.doc("//!", 0, &line);
        }
        for item in &by_path {
            for line in doc_user(&format!(
                "Rewrite candidate: rule {}, action {}: {}",
                item.rule, item.action, item.task
            )) {
                head.doc("//!", 0, &line);
            }
        }
    }
    if floats {
        // The graph's numbers are data reproduced bit for bit; one that happens to sit near a
        // mathematical constant is not a mistyped constant.
        head.line(0, "#![allow(clippy::approx_constant)]");
    }
    head.blank();
    head.line(0, &format!("use {PRELUDE}::*;"));
    head.blank();
    if !strings.hoisted.is_empty() {
        for (index, text) in strings.hoisted.iter().enumerate() {
            let line = format!("const S{index}: &str = {};", string_literal(text));
            if line.len() > CONST_WIDTH {
                head.line(0, "#[rustfmt::skip]");
            }
            head.line(0, &line);
        }
        head.blank();
    }
    head.text.push_str(&out.text);
    Ok(EjectedModule {
        source: head.text,
        by_path,
    })
}

/// The call descriptor of the task at `path`, when it ejects as a direct call.
fn mapped_call<'r>(registry: &'r BtTaskRegistry, path: &str) -> Option<&'r EjectCall> {
    match registry.doc(path)?.eject.as_ref()? {
        TaskEject::Call(call) => Some(call),
        TaskEject::ByPath => None,
    }
}

/// Whether `path` is a plain Rust path: identifiers joined by `::`.
fn is_plain_path(path: &str) -> bool {
    path.split("::").all(|segment| {
        let mut bytes = segment.bytes();
        let starts = bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_');
        starts && segment != "_" && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// Checks that a descriptor's paths are plain paths and that the call fits one line.
fn check_call(task: &str, call: &EjectCall) -> Result<(), EjectError> {
    let bad = |detail: String| EjectError::BadDescriptor {
        task: task.to_string(),
        detail,
    };
    if call.args.len() > CALL_ARGS {
        return Err(bad(format!("more than {CALL_ARGS} arguments")));
    }
    for path in std::iter::once(&call.function).chain(call.args.iter().map(|a| &a.convert)) {
        if !is_plain_path(path) {
            return Err(bad(format!("{path:?} is not a plain path")));
        }
        if path.len() > PATH_CHARS {
            return Err(bad(format!("{path:?} is longer than {PATH_CHARS} characters")));
        }
    }
    Ok(())
}

/// The statements of a mapped call: one conversion per argument, the call, the status.
fn call_stmts(call: &EjectCall, body: &mut Vec<Stmt>) {
    let mut args = String::from("step.world_mut()");
    for (index, arg) in call.args.iter().enumerate() {
        if arg.required {
            body.push(Stmt::new(1).code(format!("let a{index} = match {}(step) {{", arg.convert)));
            body.push(Stmt::new(2).code("Some(v) => v,"));
            body.push(Stmt::new(2).code("None => return Ok(BtStatus::Failure),"));
            body.push(Stmt::new(1).code("};"));
        } else {
            body.push(Stmt::new(1).code(format!("let a{index} = {}(step);", arg.convert)));
        }
        args.push_str(if arg.by_ref { ", &" } else { ", " });
        let _ = write!(args, "a{index}");
    }
    let function = &call.function;
    match call.result {
        EjectResult::Bool => {
            body.push(Stmt::new(1).code(format!("let ok = {function}({args});")));
            body.push(Stmt::new(1).code("Ok(status(ok))"));
        }
        EjectResult::Some => {
            body.push(Stmt::new(1).code(format!("let done = {function}({args});")));
            body.push(Stmt::new(1).code("Ok(status(done.is_some()))"));
        }
        EjectResult::Done => {
            body.push(Stmt::new(1).code(format!("{function}({args});")));
            body.push(Stmt::new(1).code("Ok(BtStatus::Success)"));
        }
    }
}

/// The statement binding `to`, the entity an emit or toggle step addresses. `None` for a literal
/// target, which no compiled graph holds.
fn target_stmt(target: Option<&CBinding>) -> Option<Stmt> {
    match target {
        None => Some(Stmt::new(1).code("let to = step.entity();")),
        Some(CBinding::Ref(scope, bare, _)) => Some(
            Stmt::new(1)
                .code(format!("let to = step.target({}, ", scope_expr(*scope)))
                .text(bare)
                .code(")?;"),
        ),
        Some(CBinding::Literal(_)) => None,
    }
}

/// A scope as an expression of the generated module.
fn scope_expr(scope: Scope) -> String {
    match scope {
        Scope::Local => "LogicScope::Local".to_string(),
        Scope::Entity => "LogicScope::Entity".to_string(),
        Scope::World(index) => format!("LogicScope::World({index})"),
        Scope::Event => "LogicScope::Event".to_string(),
    }
}

/// A scope's blackboard as an expression of a generated condition.
fn board_expr(scope: Scope) -> String {
    match scope {
        Scope::Local => "s.local()".to_string(),
        Scope::Entity => "s.entity()".to_string(),
        Scope::World(index) => format!("s.world({index})"),
        Scope::Event => "s.event()".to_string(),
    }
}

/// A float as a literal that parses back to the same bits: the shortest text that round-trips, with
/// its type. A value that is not finite has no literal and is written by its bits.
fn float(value: f32) -> String {
    if value.is_finite() {
        format!("{value:?}f32")
    } else {
        format!("f32::from_bits({:#x}u32)", value.to_bits())
    }
}

// ---- Conditions ----

/// One blackboard test of a condition.
enum Test<'g> {
    Key(&'g str),
    Has(&'g str),
    Compare(&'g str, CompareOp, f32),
    Text(&'g str, &'g str),
}

/// A condition with its constants folded away: a `Const` is only ever the root.
enum Cond<'g> {
    Const(bool),
    Test(Scope, Test<'g>),
    Not(Box<Cond<'g>>),
    All(Vec<Cond<'g>>),
    Any(Vec<Cond<'g>>),
}

fn fold(cond: &CCond) -> Cond<'_> {
    match cond {
        CCond::Leaf(scope, leaf) => fold_leaf(*scope, leaf),
        CCond::Not(inner) => fold_not(fold(inner)),
        CCond::All(items) => fold_join(items.iter().map(fold), true),
        CCond::Any(items) => fold_join(items.iter().map(fold), false),
    }
}

fn fold_leaf(scope: Scope, leaf: &Condition) -> Cond<'_> {
    match leaf {
        Condition::Always => Cond::Const(true),
        Condition::Key(key) => Cond::Test(scope, Test::Key(key)),
        Condition::Has(key) => Cond::Test(scope, Test::Has(key)),
        Condition::Compare { key, op, value } => Cond::Test(scope, Test::Compare(key, *op, *value)),
        Condition::Text { key, value } => Cond::Test(scope, Test::Text(key, value)),
        Condition::Not(inner) => fold_not(fold_leaf(scope, inner)),
        Condition::All(items) => fold_join(items.iter().map(|c| fold_leaf(scope, c)), true),
        Condition::Any(items) => fold_join(items.iter().map(|c| fold_leaf(scope, c)), false),
    }
}

fn fold_not(inner: Cond<'_>) -> Cond<'_> {
    match inner {
        Cond::Const(value) => Cond::Const(!value),
        Cond::Not(inner) => *inner,
        other => Cond::Not(Box::new(other)),
    }
}

/// Folds an `All` (`all` true) or an `Any`: an operand equal to the join's neutral value drops out,
/// one equal to its absorbing value decides it. The tests are pure reads, so dropping operands the
/// interpreter would have skipped or evaluated changes nothing.
fn fold_join<'g>(items: impl Iterator<Item = Cond<'g>>, all: bool) -> Cond<'g> {
    let mut kept = Vec::new();
    for item in items {
        match item {
            Cond::Const(value) if value == all => {}
            Cond::Const(value) => return Cond::Const(value),
            other => kept.push(other),
        }
    }
    if kept.len() > 1 {
        return if all { Cond::All(kept) } else { Cond::Any(kept) };
    }
    kept.pop().unwrap_or(Cond::Const(all))
}

/// The expression of one test, appended to `stmt`. A comparison first binds its float read in `lets`.
fn test_expr(
    stmt: Stmt,
    scope: Scope,
    test: &Test<'_>,
    n: usize,
    lets: &mut Vec<Stmt>,
    floats: &mut bool,
) -> Stmt {
    let board = board_expr(scope);
    match test {
        Test::Key(key) => stmt.code(format!("{board}.get_bool(")).text(key).code(")"),
        Test::Has(key) => stmt.code(format!("{board}.contains(")).text(key).code(")"),
        Test::Compare(key, op, value) => {
            *floats = true;
            lets.push(
                Stmt::new(1)
                    .code(format!("let v{n} = {board}.try_get_float("))
                    .text(key)
                    .code(");"),
            );
            let op = match op {
                CompareOp::Lt => "<",
                CompareOp::Le => "<=",
                CompareOp::Eq => "==",
                CompareOp::Ne => "!=",
                CompareOp::Ge => ">=",
                CompareOp::Gt => ">",
            };
            stmt.code(format!("v{n}.is_some_and(|v| v {op} {})", float(*value)))
        }
        Test::Text(key, value) => stmt
            .code(format!("text_is({board}.get("))
            .text(key)
            .code("), ")
            .text(value)
            .code(")"),
    }
}

/// Joins operands with `op`, binding groups of [`JOIN_OPERANDS`] first when there are more.
fn join(mut operands: Vec<String>, op: &str, lets: &mut Vec<Stmt>, next: &mut usize) -> String {
    while operands.len() > JOIN_OPERANDS {
        let mut merged = Vec::with_capacity(operands.len().div_ceil(JOIN_OPERANDS));
        for group in operands.chunks(JOIN_OPERANDS) {
            if let [single] = group {
                merged.push(single.clone());
                continue;
            }
            let n = *next;
            *next += 1;
            lets.push(Stmt::new(1).code(format!("let c{n} = {};", group.join(op))));
            merged.push(format!("c{n}"));
        }
        operands = merged;
    }
    operands.join(op)
}

/// Binds the value of `cond` to a variable in `lets` and returns the variable's name.
fn cond_operand(cond: &Cond<'_>, lets: &mut Vec<Stmt>, next: &mut usize, floats: &mut bool) -> String {
    let expr = match cond {
        Cond::Const(value) => return value.to_string(),
        Cond::Test(scope, test) => {
            let n = *next;
            *next += 1;
            let stmt = Stmt::new(1).code(format!("let c{n} = "));
            let stmt = test_expr(stmt, *scope, test, n, lets, floats);
            lets.push(stmt.code(";"));
            return format!("c{n}");
        }
        Cond::Not(inner) => format!("!{}", cond_operand(inner, lets, next, floats)),
        Cond::All(items) => {
            let operands = items
                .iter()
                .map(|c| cond_operand(c, lets, next, floats))
                .collect();
            join(operands, " && ", lets, next)
        }
        Cond::Any(items) => {
            let operands = items
                .iter()
                .map(|c| cond_operand(c, lets, next, floats))
                .collect();
            join(operands, " || ", lets, next)
        }
    };
    let n = *next;
    *next += 1;
    lets.push(Stmt::new(1).code(format!("let c{n} = {expr};")));
    format!("c{n}")
}

/// The statements of a rule's condition: the bindings go to `lets`, the returned statement is the
/// function's tail expression (the root is never bound and returned).
fn cond_tail(cond: &Cond<'_>, lets: &mut Vec<Stmt>, next: &mut usize, floats: &mut bool) -> Stmt {
    match cond {
        Cond::Const(value) => Stmt::new(1).code(value.to_string()),
        Cond::Test(scope, test) => {
            let n = *next;
            *next += 1;
            test_expr(Stmt::new(1), *scope, test, n, lets, floats)
        }
        Cond::Not(inner) => {
            let operand = cond_operand(inner, lets, next, floats);
            Stmt::new(1).code(format!("!{operand}"))
        }
        Cond::All(items) => {
            let operands = items
                .iter()
                .map(|c| cond_operand(c, lets, next, floats))
                .collect();
            Stmt::new(1).code(join(operands, " && ", lets, next))
        }
        Cond::Any(items) => {
            let operands = items
                .iter()
                .map(|c| cond_operand(c, lets, next, floats))
                .collect();
            Stmt::new(1).code(join(operands, " || ", lets, next))
        }
    }
}

// ---- Text ----

/// The text being built, one line at a time.
#[derive(Default)]
struct Out {
    text: String,
}

impl Out {
    /// Appends `line` at nesting `depth`.
    fn line(&mut self, depth: usize, line: &str) {
        for _ in 0..depth {
            self.text.push_str("    ");
        }
        self.text.push_str(line);
        self.text.push('\n');
    }

    /// Appends an empty line.
    fn blank(&mut self) {
        self.text.push('\n');
    }

    /// Appends one doc comment line (`marker` is `///` or `//!`); an empty `text` is a paragraph break.
    fn doc(&mut self, marker: &str, depth: usize, text: &str) {
        if text.is_empty() {
            self.line(depth, marker);
        } else {
            self.line(depth, &format!("{marker} {text}"));
        }
    }
}

/// A piece of a statement.
enum Part {
    /// Text of the generator's own.
    Code(String),
    /// A user string, written as a string literal or as the name of its constant.
    Text(String),
}

/// One line of generated code with its user strings still apart.
struct Stmt {
    depth: usize,
    parts: Vec<Part>,
}

impl Stmt {
    fn new(depth: usize) -> Self {
        Self {
            depth,
            parts: Vec::new(),
        }
    }

    fn code(mut self, code: impl Into<String>) -> Self {
        self.parts.push(Part::Code(code.into()));
        self
    }

    fn text(mut self, text: &str) -> Self {
        self.parts.push(Part::Text(text.to_string()));
        self
    }

    /// Appends a definition literal as a `Literal` expression.
    fn literal(self, literal: &Literal, floats: &mut bool) -> Self {
        match literal {
            Literal::Bool(v) => self.code(format!("Literal::Bool({v})")),
            Literal::Int(v) => self.code(format!("Literal::Int({v}i64)")),
            Literal::Float(v) => {
                *floats = true;
                self.code(format!("Literal::Float({})", float(*v)))
            }
            Literal::String(v) => self.code("Literal::String(String::from(").text(v).code("))"),
        }
    }

    /// Appends a blackboard value as a `BbValue` expression. `None` for a value no literal compiles to.
    fn value(self, value: &BbValue, floats: &mut bool) -> Option<Self> {
        match value {
            BbValue::Bool(v) => Some(self.code(format!("BbValue::Bool({v})"))),
            BbValue::Int(v) => Some(self.code(format!("BbValue::Int({v}i64)"))),
            BbValue::Float(v) => {
                *floats = true;
                Some(self.code(format!("BbValue::Float({})", float(*v))))
            }
            BbValue::String(v) => Some(self.code("BbValue::String(String::from(").text(v).code("))")),
            _ => None,
        }
    }
}

/// The user strings hoisted into constants, in order of first use.
#[derive(Default)]
struct Strings {
    hoisted: Vec<String>,
}

impl Strings {
    /// The name of the constant holding `text`.
    fn constant(&mut self, text: &str) -> String {
        let index = match self.hoisted.iter().position(|held| held == text) {
            Some(index) => index,
            None => {
                self.hoisted.push(text.to_string());
                self.hoisted.len() - 1
            }
        };
        format!("S{index}")
    }

    /// Writes `stmt` as one line. A string that is short and plain stays inline while the line fits
    /// `INLINE_WIDTH`; otherwise the longest inline string moves to a constant until it does.
    fn write(&mut self, out: &mut Out, stmt: Stmt) {
        let mut hoist: Vec<bool> = stmt
            .parts
            .iter()
            .map(|part| matches!(part, Part::Text(text) if !is_inline(text)))
            .collect();
        loop {
            let mut width = stmt.depth * 4;
            let mut longest: Option<(usize, usize)> = None;
            for (index, part) in stmt.parts.iter().enumerate() {
                match part {
                    Part::Code(code) => width += code.len(),
                    Part::Text(_) if hoist[index] => width += HOISTED_WIDTH,
                    Part::Text(text) => {
                        width += text.len() + 2;
                        if longest.is_none_or(|(_, len)| text.len() > len) {
                            longest = Some((index, text.len()));
                        }
                    }
                }
            }
            match longest {
                Some((index, _)) if width > INLINE_WIDTH => hoist[index] = true,
                _ => break,
            }
        }
        let mut line = String::new();
        for (part, hoisted) in stmt.parts.iter().zip(hoist) {
            match part {
                Part::Code(code) => line.push_str(code),
                Part::Text(text) if hoisted => line.push_str(&self.constant(text)),
                Part::Text(text) => line.push_str(&string_literal(text)),
            }
        }
        out.line(stmt.depth, &line);
    }
}

/// Whether a user string may sit inline in a statement: short, and made only of characters a string
/// literal holds as they are.
fn is_inline(text: &str) -> bool {
    text.len() <= INLINE_CHARS
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_ /:.-".contains(&b))
}

/// `text` as a string literal. The literal is pure ASCII: a quote and a backslash are escaped, and
/// every character outside printable ASCII (line breaks and direction controls among them) is written
/// as `\u{..}`, so no input ends the literal or changes how the line reads.
fn string_literal(text: &str) -> String {
    let mut literal = String::with_capacity(text.len() + 2);
    literal.push('"');
    for c in text.chars() {
        match c {
            '"' => literal.push_str("\\\""),
            '\\' => literal.push_str("\\\\"),
            ' '..='~' => literal.push(c),
            _ => {
                let _ = write!(literal, "\\u{{{:x}}}", u32::from(c));
            }
        }
    }
    literal.push('"');
    literal
}

/// Whether `c` ends a line in some editor or renderer.
fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// Whether `c` is an invisible format character: a direction control, a joiner, a tag. The compiler
/// rejects the direction controls in comments, and none of them shows in a review.
fn is_format_control(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{61c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// One word of doc text with everything Markdown or rustdoc would act on made inert: the characters
/// that open code, emphasis, links, HTML, headings and tables get a backslash, `://` is broken so no
/// bare link forms, and a format character is written out as visible `\u{..}` text.
fn doc_word(word: &str) -> String {
    let chars: Vec<char> = word.chars().collect();
    let mut escaped = String::with_capacity(word.len());
    for (index, &c) in chars.iter().enumerate() {
        let before = index.checked_sub(1).and_then(|i| chars.get(i)).copied();
        let after = chars.get(index + 1).copied();
        match c {
            '\\' | '`' | '~' | '*' | '<' | '>' | '[' | ']' | '&' | '#' | '|' | '$' => {
                escaped.push('\\');
                escaped.push(c);
            }
            '_' => {
                let inside = before.is_some_and(|b| b.is_ascii_alphanumeric())
                    && after.is_some_and(|a| a.is_ascii_alphanumeric());
                if !inside {
                    escaped.push('\\');
                }
                escaped.push('_');
            }
            ':' if after == Some('/') => escaped.push_str("\\:"),
            _ if is_format_control(c) => {
                let _ = write!(escaped, "\\\\u{{{:x}}}", u32::from(c));
            }
            _ => escaped.push(c),
        }
    }
    escaped
}

/// Makes the start of a doc line inert: a leading punctuation character (a list, quote, heading or
/// rule marker) gets a backslash, and so does the delimiter after leading digits (a numbered list).
fn doc_line_start(line: &mut String) {
    let Some(first) = line.chars().next() else {
        return;
    };
    if first == '\\' {
        return;
    }
    if first.is_ascii_punctuation() {
        line.insert(0, '\\');
        return;
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && matches!(line.as_bytes().get(digits), Some(b'.' | b')')) {
        line.insert(digits, '\\');
    }
}

/// Wraps words into lines of at most [`DOC_WIDTH`] columns (a longer word takes a line of its own).
fn wrap(words: impl Iterator<Item = String>, lines: &mut Vec<String>) {
    let mut line = String::new();
    let mut width = 0;
    for word in words {
        let word_width = word.chars().count();
        if width > 0 && width + 1 + word_width > DOC_WIDTH {
            lines.push(std::mem::take(&mut line));
            width = 0;
        }
        if width > 0 {
            line.push(' ');
            width += 1;
        }
        line.push_str(&word);
        width += word_width;
    }
    if width > 0 {
        lines.push(line);
    }
}

/// User text as the lines of a line doc comment (without the comment marker; an empty line is a
/// paragraph break). Every kind of line break splits the text, runs of white space and control
/// characters become one space, each line is trimmed, and blank lines are kept one at a time and
/// never first or last. The result is empty when the text holds nothing visible.
fn doc_user(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.replace("\r\n", "\n").split(is_line_break) {
        let words = raw
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|word| !word.is_empty())
            .map(doc_word);
        let before = lines.len();
        wrap(words, &mut lines);
        for line in &mut lines[before..] {
            doc_line_start(line);
        }
        if lines.len() == before && lines.last().is_some_and(|last| !last.is_empty()) {
            lines.push(String::new());
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

/// Text of the generator's own, wrapped as doc lines.
fn doc_fixed(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    wrap(text.split(' ').map(str::to_string), &mut lines);
    lines
}

// ---- Names ----

/// Every word the language reserves in some edition or position.
const KEYWORDS: &[&str] = &[
    "abstract",
    "as",
    "async",
    "auto",
    "await",
    "become",
    "box",
    "break",
    "const",
    "continue",
    "crate",
    "default",
    "do",
    "dyn",
    "else",
    "enum",
    "extern",
    "false",
    "final",
    "fn",
    "for",
    "gen",
    "if",
    "impl",
    "in",
    "let",
    "loop",
    "macro",
    "macro_rules",
    "match",
    "mod",
    "move",
    "mut",
    "override",
    "priv",
    "pub",
    "raw",
    "ref",
    "return",
    "safe",
    "self",
    "static",
    "struct",
    "super",
    "trait",
    "true",
    "try",
    "type",
    "typeof",
    "union",
    "unsafe",
    "unsized",
    "use",
    "virtual",
    "where",
    "while",
    "yield",
];

/// Names the generated module uses itself: its items, the lower-case names of the prelude it imports
/// whole, and the parameters and variables of its functions.
const RESERVED: &[&str] = &[
    "action", "def", "done", "graph", "key", "main", "name", "ok", "program", "registry", "rule", "s",
    "status", "step", "tasks", "text_is", "to", "v", "value",
];

/// A rule name as the base of its function names: lower-case ASCII letters, digits and single
/// underscores, never empty, never a keyword or a name the module uses, at most [`NAME_CHARS`] long.
/// Total: every string maps to a valid identifier.
fn mangle(name: &str) -> String {
    let mut base = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            base.push(c.to_ascii_lowercase());
        } else if !base.is_empty() && !base.ends_with('_') {
            base.push('_');
        }
    }
    let clip = |text: &mut String| {
        text.truncate(NAME_CHARS);
        while text.ends_with('_') {
            text.pop();
        }
    };
    clip(&mut base);
    if base.is_empty() {
        base.push_str("unnamed");
    }
    let digit = base.starts_with(|c: char| c.is_ascii_digit());
    if digit || KEYWORDS.contains(&base.as_str()) || RESERVED.contains(&base.as_str()) {
        base.insert_str(0, "rule_");
        clip(&mut base);
    }
    base
}

/// The function names of one rule: the action dispatch, the condition, one per action.
fn family(base: &str, actions: usize) -> impl Iterator<Item = String> + '_ {
    let fixed = [base.to_string(), format!("{base}_when")];
    fixed
        .into_iter()
        .chain((0..actions).map(move |index| format!("{base}_{index}")))
}

/// The base name of each rule's functions, in declaration order. Two rules whose names mangle alike
/// (or whose function names would meet) are told apart by a numeric suffix: the first free one,
/// counted from 2, so a rule's name depends only on the rules declared before it.
fn rule_names(graph: &CompiledLogicGraph) -> Vec<String> {
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut names = Vec::with_capacity(graph.rules.len());
    for rule in &graph.rules {
        let base = mangle(&rule.name);
        let actions = rule.actions.len();
        let mut candidate = base.clone();
        let mut suffix = 1u32;
        while family(&candidate, actions).any(|name| taken.contains(&name)) {
            suffix += 1;
            candidate = format!("{base}_{suffix}");
        }
        taken.extend(family(&candidate, actions));
        names.push(candidate);
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_ai::logic::LogicGraphDef;

    fn eject(rules: &str) -> EjectedModule {
        let text = format!("(format_version: 3, rules: [{rules}])");
        let def = LogicGraphDef::from_ron(&text).expect("the test graph parses");
        let registry = BtTaskRegistry::default();
        let graph = LogicGraph::compile(&def, &registry).expect("the test graph compiles");
        eject_logic_graph(&graph, &registry, &EjectOptions::default()).expect("the test graph ejects")
    }

    #[test]
    fn mangle_gives_an_identifier_for_any_name() {
        assert_eq!(mangle("Open the Door!"), "open_the_door");
        assert_eq!(mangle("  --  "), "unnamed");
        assert_eq!(mangle(""), "unnamed");
        assert_eq!(mangle("fn"), "rule_fn");
        assert_eq!(mangle("Self"), "rule_self");
        assert_eq!(mangle("step"), "rule_step");
        assert_eq!(mangle("3 strikes"), "rule_3_strikes");
        assert_eq!(mangle("ünïcödé"), "n_c_d");
        assert_eq!(mangle("日本語"), "unnamed");
        assert_eq!(mangle("a\u{202e}b */ fn main() {}"), "a_b_fn_main");
        assert_eq!(mangle("r#\"x\"#"), "r_x");
        let long = mangle("a very long rule name that goes on and on");
        assert_eq!(long, "a_very_long_rule_nam");
        assert!(long.len() <= NAME_CHARS);
        for name in [
            "",
            "fn",
            "9",
            "_",
            "é",
            "match",
            "a__b",
            "status",
            "macro_rules",
            "x".repeat(300).as_str(),
        ] {
            let id = mangle(name);
            let mut bytes = id.bytes();
            assert!(
                bytes.next().is_some_and(|b| b.is_ascii_lowercase()),
                "{name:?} gave {id:?}"
            );
            assert!(bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'));
            assert!(!KEYWORDS.contains(&id.as_str()) && !RESERVED.contains(&id.as_str()));
            assert!(id.len() <= NAME_CHARS && !id.ends_with('_') && !id.contains("__"));
        }
    }

    #[test]
    fn rules_that_mangle_alike_get_stable_suffixes() {
        let module = eject(
            r#"(name: "open", event: Start, actions: [
                   (task: "logic::EnableEntity"), (task: "logic::EnableEntity"), (task: "logic::EnableEntity"),
               ]),
               (name: "Open", event: Start),
               (name: "open 2", event: Start),
               (name: "open when", event: Start),
               (name: "OPEN", event: Start)"#,
        );
        // `open` owns open, open_when, open_0, open_1 and open_2, so each later rule moves on.
        for expected in [
            "fn open_when(",
            "fn open(",
            "fn open_2(",
            "fn open_3_when(",
            "fn open_2_2_when(",
            "fn open_when_2_when(",
            "fn open_4_when(",
        ] {
            assert!(
                module.source.contains(expected),
                "missing {expected} in:\n{}",
                module.source
            );
        }
    }

    #[test]
    fn a_string_literal_is_ascii_and_cannot_be_closed() {
        assert_eq!(string_literal("plain"), "\"plain\"");
        assert_eq!(string_literal("a\"b\\c"), "\"a\\\"b\\\\c\"");
        assert_eq!(string_literal("x\ny\r\u{2028}"), "\"x\\u{a}y\\u{d}\\u{2028}\"");
        assert_eq!(string_literal("\u{202e}é"), "\"\\u{202e}\\u{e9}\"");
        let hostile = "\"; fn main() {} // \u{202e} */ r#\"\n\\";
        let literal = string_literal(hostile);
        assert!(literal.is_ascii());
        let inner = &literal[1..literal.len() - 1];
        // Every quote inside is escaped, and the literal does not end in an open escape.
        let mut escaped = false;
        for c in inner.chars() {
            assert!(escaped || c != '"');
            escaped = !escaped && c == '\\';
        }
        assert!(!escaped);
    }

    #[test]
    fn doc_text_stays_inside_line_comments() {
        assert_eq!(doc_user("one\ntwo"), ["one", "two"]);
        assert_eq!(
            doc_user("a\r\n\r\n\r\nb\u{2028}c\u{2029}d\u{85}e\u{b}f\u{c}g"),
            ["a", "", "b", "c", "d", "e", "f", "g"]
        );
        assert_eq!(doc_user("  \t "), Vec::<String>::new());
        assert_eq!(doc_user("\n\n"), Vec::<String>::new());
        assert_eq!(doc_user("end */ fn x() {}"), ["end \\*/ fn x() {}"]);
        assert_eq!(doc_user("```rust"), ["\\`\\`\\`rust"]);
        assert_eq!(doc_user("    indented"), ["indented"]);
        assert_eq!(doc_user("- item"), ["\\- item"]);
        assert_eq!(doc_user("1. item"), ["1\\. item"]);
        assert_eq!(doc_user("# Title"), ["\\# Title"]);
        assert_eq!(doc_user("> quote"), ["\\> quote"]);
        assert_eq!(doc_user("[link](x) <b> &amp;"), ["\\[link\\](x) \\<b\\> \\&amp;"]);
        assert_eq!(doc_user("see http://x.y"), ["see http\\://x.y"]);
        assert_eq!(doc_user("snake_case _em_"), ["snake_case \\_em\\_"]);
        assert_eq!(doc_user("a\u{202e}b\u{200b}"), ["a\\\\u{202e}b\\\\u{200b}"]);
        assert_eq!(doc_user("tab\there\u{0}null"), ["tab here null"]);
        let long = doc_user(&"word ".repeat(60));
        assert!(long.len() > 1 && long.iter().all(|line| line.len() <= DOC_WIDTH));
        assert_eq!(doc_user("x\ry"), ["x", "y"]);
        assert_eq!(doc_user("x\r\ny"), ["x", "y"]);
        assert_eq!(doc_user("a\\"), ["a\\\\"]);
        for text in [
            "*/",
            "\u{202e}",
            "=== \n---",
            "+ plus",
            "~~~",
            "| a | b |",
            ": term",
            "!bang",
            "\u{feff}x",
        ] {
            for line in doc_user(text) {
                assert!(
                    !line
                        .chars()
                        .any(|c| is_line_break(c) || is_format_control(c) || c.is_control())
                );
                assert!(line.trim() == line && line.starts_with('\\'), "{line:?}");
            }
        }
    }

    #[test]
    fn floats_print_back_to_the_same_bits() {
        // Zero, negative zero, one, a fraction, the nearest value to pi, the smallest and largest
        // subnormals, the smallest normal, the largest and smallest finite values; then a sweep.
        let named = [
            0x0000_0000u32,
            0x8000_0000,
            0x3f80_0000,
            0xbfc0_0000,
            0x3dcc_cccd,
            0x4049_0fdb,
            0x0000_0001,
            0x007f_ffff,
            0x0080_0000,
            0x7f7f_ffff,
            0xff7f_ffff,
        ];
        let sweep = (0..4000u32).map(|i| i.wrapping_mul(0x9e37_79b9));
        for bits in named.into_iter().chain(sweep) {
            let value = f32::from_bits(bits);
            if !value.is_finite() {
                assert_eq!(float(value), format!("f32::from_bits({bits:#x}u32)"));
                continue;
            }
            let text = float(value);
            let digits = text.strip_suffix("f32").expect("the type suffix");
            let back: f32 = digits.parse().expect("the literal parses");
            assert_eq!(back.to_bits(), bits, "{text}");
            assert!(
                digits.bytes().all(|b| b.is_ascii_digit() || b"-.e".contains(&b)),
                "{text}"
            );
        }
        assert_eq!(float(f32::from_bits(0x8000_0000)), "-0.0f32");
        assert_eq!(float(f32::INFINITY), "f32::from_bits(0x7f800000u32)");
    }

    #[test]
    fn conditions_fold_constants_and_keep_the_root_as_the_tail() {
        let module = eject(
            r#"(name: "always", event: Start),
               (name: "both", event: Start, condition: All([Key("a"), Always, Not(Compare(key: "local/n", op: Ge, value: 3.0))])),
               (name: "never", event: Start, condition: Any([])),
               (name: "one", event: Start, condition: All([Any([Has("entity/k")])]))"#,
        );
        let source = &module.source;
        assert!(
            source.contains("fn always_when(_s: &LogicScopes<'_>) -> bool {\n    true\n}"),
            "{source}"
        );
        assert!(
            source.contains("fn never_when(_s: &LogicScopes<'_>) -> bool {\n    false\n}"),
            "{source}"
        );
        assert!(
            source.contains(
                "fn both_when(s: &LogicScopes<'_>) -> bool {\n    let c0 = s.entity().get_bool(\"a\");\n    \
                 let v1 = s.local().try_get_float(\"n\");\n    let c1 = v1.is_some_and(|v| v >= 3.0f32);\n    \
                 let c2 = !c1;\n    c0 && c2\n}"
            ),
            "{source}"
        );
        assert!(
            source.contains("fn one_when(s: &LogicScopes<'_>) -> bool {\n    s.entity().contains(\"k\")\n}"),
            "{source}"
        );
        assert!(source.contains("#![allow(clippy::approx_constant)]"));
        assert!(module.by_path.is_empty());
    }

    #[test]
    fn long_or_unusual_strings_move_into_constants() {
        let module = eject(
            r#"(name: "say \"hi\"", event: EntityEvent("an event with a rather long name, and a comma"), actions: [
                   (task: "logic::EmitEvent", set: { "event": Literal(String("short")) }),
               ])"#,
        );
        let source = &module.source;
        assert!(
            source.contains("const S0: &str = \"say \\\"hi\\\"\";"),
            "{source}"
        );
        assert!(source.contains("const S1: &str = \"an event with a rather long name, and a comma\";"));
        assert!(source.contains("    def.on_event(S0, S1);"), "{source}");
        assert!(source.contains("    step.emit(\"short\", to)"), "{source}");
        assert!(!source.contains("approx_constant"));
    }

    #[test]
    fn an_ejected_graph_is_not_ejected_again() {
        struct Nothing;
        impl regia_ai::logic::LogicProgram for Nothing {
            fn condition(&self, _rule: usize, _scopes: &regia_ai::logic::LogicScopes<'_>) -> bool {
                false
            }

            fn step(
                &mut self,
                _rule: usize,
                _action: usize,
                _step: &mut regia_ai::logic::LogicStep<'_>,
            ) -> regia_ai::logic::StepResult {
                Ok(regia_ai::BtStatus::Failure)
            }
        }
        let registry = BtTaskRegistry::default();
        let graph = regia_ai::logic::LogicProgramDef::new(1)
            .build(&registry, Box::new(Nothing))
            .expect("an empty program graph builds");
        let result = eject_logic_graph(&graph, &registry, &EjectOptions::default());
        assert_eq!(result.err(), Some(EjectError::AlreadyEjected));
    }
}
