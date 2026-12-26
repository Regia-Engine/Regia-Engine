// SPDX-License-Identifier: MPL-2.0
//! The proof corpus: the logic graphs the build script ejects and the differential test runs. It
//! holds the kit's own test graphs, the format example, one graph over every kit action, graphs
//! whose texts try to leave their comments and string literals, and a seeded set of synthetic
//! graphs that together use every condition form, set operation and event kind.

use regia_ai::logic::{
    ActionDef, Binding, EntityVarDef, LocalDef, LogicEvent, LogicGraphDef, RuleDef, WorldVarDef,
};
use regia_ai::state_tree::{CompareOp, Condition, Literal};

/// The number of synthetic graphs.
const SYNTHETIC: u64 = 208;

/// The word the hostile texts try to turn into an item of the generated module.
pub const MARKER: &str = "evil_fn_marker";

/// One corpus graph.
pub struct ProofGraph {
    /// Name in failure messages; unique in the corpus.
    pub name: String,
    /// The label handed to the generator (the first doc line of the generated module).
    pub label: String,
    /// The graph.
    pub def: LogicGraphDef,
}

/// SplitMix64. The corpus and the test scripts draw from it, so every run sees the same graphs.
pub struct Rng(pub u64);

impl Rng {
    /// The next 64 bits.
    pub fn draw(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A number below `n` (0 when `n` is 0).
    pub fn below(&mut self, n: u64) -> u64 {
        self.draw() % n.max(1)
    }

    /// One of `items`, which must not be empty.
    pub fn pick<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.below(items.len() as u64) as usize]
    }

    /// True in `percent` of 100 draws.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// Every corpus graph, in a fixed order.
pub fn corpus() -> Vec<ProofGraph> {
    let mut graphs = vec![
        graph("kit-trigger", from_rules(KIT_TRIGGER)),
        graph("kit-health", from_rules(KIT_HEALTH)),
        graph("kit-pickup", from_rules(KIT_PICKUP)),
        graph("kit-flow", from_rules(KIT_FLOW)),
        graph("kit-mover", from_rules(KIT_MOVER)),
        graph("kit-score", from_rules(KIT_SCORE)),
        graph("kit-alloc", from_rules(KIT_ALLOC)),
        graph(
            "docs-example",
            parse(include_str!("../fixtures/logic.example.ron")),
        ),
        graph("kit-all", kit_all()),
    ];
    for i in 0..4 {
        let mut hostile = graph(&format!("hostile-{i}"), text_graph(&hostile_texts(i)));
        hostile.label = HOSTILE[(i * 3 + 1) % HOSTILE.len()].to_string();
        graphs.push(hostile);
    }
    graphs.push(graph("twin-text", text_graph(&plain_texts())));
    let long_name = "long ".repeat(40);
    let mut names: Vec<&str> = HOSTILE_NAMES.to_vec();
    names.push(&long_name);
    let long_text = format!("{} \"{MARKER}\" \u{202E}{}", "\\".repeat(60), "wide ".repeat(30));
    graphs.push(graph("hostile-names", names_graph(&names, &long_text)));
    let plain: Vec<String> = (0..names.len()).map(|i| format!("name{i}")).collect();
    let plain: Vec<&str> = plain.iter().map(String::as_str).collect();
    graphs.push(graph("twin-names", names_graph(&plain, "a plain value")));
    for i in 0..SYNTHETIC {
        graphs.push(graph(&format!("syn-{i}"), synthetic(i)));
    }
    graphs.push(graph("reload-snapshot", from_rules(r#"
        (name: "hold", event: EntityEvent("hold"), actions: [
            (task: "proof::Count", set: { "ticks": Literal(Int(3)), "by": Literal(Int(1)) }),
            (task: "logic::SetBlackboard", set: { "key": Literal(String("captured")), "value": BbRef("event/other") }),
        ])
    "#)));
    let mut reordered = graphs.last().expect("reload fixture").def.clone();
    reordered
        .rules
        .insert(0, rule("idle", on("unused"), Condition::Always, Vec::new()));
    graphs.push(graph("reload-reordered", reordered));
    graphs
}

fn graph(name: &str, def: LogicGraphDef) -> ProofGraph {
    ProofGraph {
        name: name.to_string(),
        label: name.to_string(),
        def,
    }
}

fn parse(ron: &str) -> LogicGraphDef {
    LogicGraphDef::from_ron(ron).unwrap_or_else(|e| panic!("a corpus graph does not parse: {e}"))
}

fn from_rules(rules: &str) -> LogicGraphDef {
    parse(&format!("(format_version: 3, rules: [{rules}])"))
}

fn text(value: &str) -> Binding {
    Binding::Literal(Literal::String(value.to_string()))
}

fn int(value: i64) -> Binding {
    Binding::Literal(Literal::Int(value))
}

fn float(value: f32) -> Binding {
    Binding::Literal(Literal::Float(value))
}

fn flag(value: bool) -> Binding {
    Binding::Literal(Literal::Bool(value))
}

fn bb(key: &str) -> Binding {
    Binding::BbRef(key.to_string())
}

fn act(task: &str, set: &[(&str, Binding)]) -> ActionDef {
    ActionDef {
        task: task.to_string(),
        set: set
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect(),
    }
}

fn rule(name: &str, event: LogicEvent, condition: Condition, actions: Vec<ActionDef>) -> RuleDef {
    RuleDef {
        name: name.to_string(),
        event,
        priority: 0,
        cooldown_ticks: 0,
        condition,
        actions,
    }
}

fn on(name: &str) -> LogicEvent {
    LogicEvent::EntityEvent(name.to_string())
}

const SET: &str = "logic::SetBlackboard";
const EMIT: &str = "logic::EmitEvent";

// The kit's own test graphs (`crates/regia_kit/tests`).

const KIT_TRIGGER: &str = r#"
    (name: "hurt", event: EntityEvent("trigger_enter"), actions: [
        (task: "kit::Damage", set: { "amount": Literal(Float(25.0)), "target": BbRef("event/other") }),
        (task: "logic::SetBlackboard", set: { "key": Literal(String("entered")), "value": BbRef("event/other") }),
    ]),
    (name: "bye", event: EntityEvent("trigger_exit"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("left")), "value": BbRef("event/other") }),
    ])"#;

const KIT_HEALTH: &str = r#"
    (name: "hit", event: EntityEvent("damaged"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("last_hit")), "value": BbRef("event/amount") }),
    ]),
    (name: "dead", event: EntityEvent("died"), condition: Compare(key: "entity/health", op: Le, value: 0.0), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("killer")), "value": BbRef("event/other") }),
        (task: "logic::SetBlackboard", set: { "key": Literal(String("deaths")), "op": Literal(String("increment")) }),
        (task: "kit::AddLives", set: { "amount": Literal(Int(-1)) }),
    ]),
    (name: "swing", event: Timer(every_ticks: 1), actions: [
        (task: "kit::Damage", set: { "amount": Literal(Float(10.0)), "target": BbRef("victim") }),
    ])"#;

const KIT_PICKUP: &str = r#"
    (name: "got", event: EntityEvent("picked_up"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("from")), "value": BbRef("event/other") }),
        (task: "logic::SetBlackboard", set: { "key": Literal(String("amount")), "value": BbRef("event/amount") }),
    ]),
    (name: "rich", event: Timer(every_ticks: 1), condition: Compare(key: "entity/items/coin", op: Ge, value: 4.0), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("rich")), "value": Literal(Bool(true)) }),
    ]),
    (name: "taken", event: EntityEvent("collected"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("by")), "value": BbRef("event/other") }),
        (task: "kit::AddScore", set: { "amount": Literal(Int(5)) }),
    ])"#;

const KIT_FLOW: &str = r#"
    (name: "go", event: Start, actions: [
        (task: "kit::StartCountdown", set: { "key": Literal(String("round")), "seconds": Literal(Float(0.5)) }),
        (task: "kit::Wait", set: { "seconds": Literal(Float(0.25)) }),
        (task: "logic::SetBlackboard", set: { "key": Literal(String("waited")), "value": Literal(Bool(true)) }),
    ]),
    (name: "done", event: EntityEvent("timer_done"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("timer")), "value": BbRef("event/value") }),
        (task: "kit::Win"),
    ]),
    (name: "won", event: EntityEvent("game_won"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("won")), "value": Literal(Bool(true)) }),
    ])"#;

const KIT_MOVER: &str = r#"
    (name: "land", event: EntityEvent("landed"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("landings")), "op": Literal(String("increment")) }),
    ]),
    (name: "jump", event: EntityEvent("jumped"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("jumps")), "op": Literal(String("increment")) }),
    ]),
    (name: "fell", event: EntityEvent("fell_out"), actions: [
        (task: "kit::Teleport", set: { "x": Literal(Float(0.0)), "y": Literal(Float(1.0)), "z": Literal(Float(0.0)) }),
    ])"#;

const KIT_SCORE: &str = r#"
    (name: "score", event: EntityEvent("trigger_enter"), actions: [
        (task: "kit::AddScore", set: { "amount": Literal(Int(1)) }),
        (task: "kit::Launch", set: { "target": BbRef("event/other"), "y": Literal(Float(6.0)) }),
    ])"#;

const KIT_ALLOC: &str = r#"
    (name: "in", event: EntityEvent("trigger_enter"), actions: [
        (task: "logic::SetBlackboard", set: { "key": Literal(String("who")), "value": BbRef("event/other") }),
        (task: "kit::AddScore", set: { "amount": Literal(Int(1)) }),
    ]),
    (name: "out", event: EntityEvent("trigger_exit"), actions: [
        (task: "kit::AddScore", set: { "amount": Literal(Int(-1)) }),
    ])"#;

/// Every kit action, with fixed values and with values read from the board. One or two actions per
/// rule, so an action that fails does not hide the ones after it. Events whose name ends in `_late`
/// end the round or kill an entity; the test script sends them only late in a run.
fn kit_all() -> LogicGraphDef {
    let mut def = LogicGraphDef::new();
    def.description = "Every kit action".to_string();
    def.world = vec!["game".to_string()];
    let timer = |every_ticks| LogicEvent::Timer {
        every_ticks,
        jitter_ticks: 0,
    };
    let one = |name: &str, event: LogicEvent, task: &str, set: &[(&str, Binding)]| {
        rule(name, event, Condition::Always, vec![act(task, set)])
    };
    def.rules = vec![
        one(
            "input off",
            on("ping"),
            "kit::SetInputEnabled",
            &[("enabled", flag(false)), ("target", bb("player"))],
        ),
        one(
            "input on",
            on("pong"),
            "kit::SetInputEnabled",
            &[("enabled", flag(true)), ("target", bb("player"))],
        ),
        one(
            "move",
            on("hit"),
            "kit::SetMoveEnabled",
            &[("enabled", bb("flag"))],
        ),
        one("speed", on("ping"), "kit::SetSpeed", &[("speed", float(3.5))]),
        one("speed ref", on("pong"), "kit::SetSpeed", &[("speed", bb("heat"))]),
        one(
            "port",
            on("tick2"),
            "kit::Teleport",
            &[("x", float(1.0)), ("y", float(2.0)), ("z", float(-1.0))],
        ),
        one("port to", on("hit"), "kit::Teleport", &[("to", bb("other"))]),
        one("launch", on("ping"), "kit::Launch", &[("y", float(4.0))]),
        one(
            "walk",
            timer(90),
            "kit::MoveTo",
            &[("to", bb("player")), ("speed", float(2.0))],
        ),
        one("face", on("pong"), "kit::FacePoint", &[("to", bb("player"))]),
        one(
            "face xyz",
            on("tick2"),
            "kit::FacePoint",
            &[("x", float(1.0)), ("z", float(1.0))],
        ),
        one(
            "trigger",
            on("hit"),
            "kit::SetTriggerEnabled",
            &[("enabled", bb("armed"))],
        ),
        one(
            "hurt",
            on("trigger_enter"),
            "kit::Damage",
            &[
                ("amount", float(5.0)),
                ("target", bb("event/other")),
                ("source", bb("other")),
            ],
        ),
        one(
            "mend",
            on("trigger_exit"),
            "kit::Heal",
            &[("amount", float(3.0)), ("target", bb("event/other"))],
        ),
        one(
            "set health",
            on("tick2"),
            "kit::SetHealth",
            &[("value", float(55.0)), ("target", bb("victim"))],
        ),
        one(
            "kill",
            on("boom_late"),
            "kit::Kill",
            &[("target", bb("victim")), ("source", bb("player"))],
        ),
        one(
            "give",
            on("ping"),
            "kit::GiveItem",
            &[("item", text("coin")), ("amount", int(2))],
        ),
        one(
            "give ref",
            on("pong"),
            "kit::GiveItem",
            &[
                ("item", bb("evt")),
                ("amount", bb("bonus")),
                ("target", bb("player")),
            ],
        ),
        one(
            "take",
            on("hit"),
            "kit::TakeItem",
            &[("item", text("coin")), ("amount", int(1))],
        ),
        rule(
            "rest",
            timer(45),
            Condition::Always,
            vec![
                act("kit::Wait", &[("seconds", float(0.1))]),
                act(SET, &[("key", text("rested")), ("op", text("increment"))]),
            ],
        ),
        one(
            "count",
            LogicEvent::Start,
            "kit::StartCountdown",
            &[("key", text("round")), ("seconds", float(0.75))],
        ),
        one(
            "stop",
            on("tick2"),
            "kit::StopCountdown",
            &[("key", text("round"))],
        ),
        one("score", on("ping"), "kit::AddScore", &[("amount", int(2))]),
        one("lives", on("pong"), "kit::AddLives", &[("amount", bb("bonus"))]),
        one("win", on("win_late"), "kit::Win", &[]),
        one("lose", on("lose_late"), "kit::Lose", &[]),
        one("pause", on("pause_late"), "kit::Pause", &[("paused", bb("flag"))]),
    ];
    def
}

/// Texts that try to end the comment or string literal the generator puts them in. Each holds
/// [`MARKER`], which must never show up as code.
const HOSTILE: &[&str] = &[
    "\"; } pub fn evil_fn_marker() { let _ = \"",
    "*/ pub fn evil_fn_marker() {} /*",
    "line one\npub fn evil_fn_marker() {}\r\nline three\rpub fn evil_fn_marker() {}",
    "a\u{2028}pub fn evil_fn_marker() {}\u{2029}b",
    "\u{202E}evil_fn_marker\u{202C} \u{2066}mod evil_fn_marker {}\u{2069}",
    "r#\"evil_fn_marker\"# r##\"\"## pub struct evil_fn_marker;",
    "back\\slash \\\" pub fn evil_fn_marker() {} \\",
    "```\nlet evil_fn_marker = ();\n```\n[link](evil_fn_marker) `code` **bold** # heading",
    "\0\u{1b}[31m\t\u{7f}\u{feff}evil_fn_marker",
    "//! evil_fn_marker\n#![no_std]\n/// doc\n#[derive(evil_fn_marker)]",
    "{} {{ }} {0} %s $crate ${evil_fn_marker} #{evil_fn_marker}",
    "'a' '\\'' b'x' '\"' pub static evil_fn_marker: u8 = 0;",
];

/// The hostile texts that hold no `/`, which a local name and a board name may not contain.
const HOSTILE_PLAIN: &[&str] = &[
    "\"; } pub fn evil_fn_marker() { let _ = \"",
    "line one\npub fn evil_fn_marker() {}\r\nline three\rpub fn evil_fn_marker() {}",
    "a\u{2028}pub fn evil_fn_marker() {}\u{2029}b",
    "\u{202E}evil_fn_marker\u{202C} \u{2066}mod evil_fn_marker {}\u{2069}",
    "r#\"evil_fn_marker\"# r##\"\"## pub struct evil_fn_marker;",
    "back\\slash \\\" pub fn evil_fn_marker() {} \\",
    "\0\u{1b}[31m\t\u{7f}\u{feff}evil_fn_marker",
    "'a' '\\'' b'x' '\"' pub static evil_fn_marker: u8 = 0;",
];

/// Rule names that are Rust keywords, names the generated module uses itself, names that mangle
/// alike, and names with nothing an identifier can keep.
const HOSTILE_NAMES: &[&str] = &[
    "fn",
    "self",
    "Self",
    "crate",
    "super",
    "match",
    "async",
    "dyn",
    "r#type",
    "_",
    "__",
    "9lives",
    "ünïcode",
    "a-b c",
    "a_b_c",
    "a b-c",
    "struct",
    "graph",
    "step",
    "s",
    "S0",
    "S1",
    "tasks",
    "Program",
    "LogicStep",
    "main",
    "std",
    "core",
    "regia_ai",
    "status",
    "text_is",
    "true",
    "false",
    "abstract",
    "union",
    "macro_rules",
    "'static",
    "!",
    "\u{202E}",
    "\n",
    " ",
    "pub fn evil_fn_marker() {}",
];

/// The user texts of one text graph.
struct Texts {
    description: String,
    rules: [String; 3],
    /// A local's name (no `/`).
    local: String,
    /// A world board's name (no `/`).
    board: String,
    key: String,
    event: String,
    value: String,
    /// A parameter key of a registered task.
    param: String,
}

fn hostile_texts(index: usize) -> Texts {
    let any = |slot: usize| HOSTILE[(index * 5 + slot) % HOSTILE.len()].to_string();
    let plain = |slot: usize| HOSTILE_PLAIN[(index * 3 + slot) % HOSTILE_PLAIN.len()].to_string();
    Texts {
        description: any(0),
        rules: [any(1), any(2), any(3)],
        local: plain(0),
        board: plain(1),
        key: any(4),
        event: any(5),
        value: any(6),
        param: any(7),
    }
}

fn plain_texts() -> Texts {
    Texts {
        description: "A graph of plain texts".to_string(),
        rules: ["first".to_string(), "second".to_string(), "third".to_string()],
        local: "memo".to_string(),
        board: "level".to_string(),
        key: "note".to_string(),
        event: "ping".to_string(),
        value: "hello".to_string(),
        param: "extra".to_string(),
    }
}

/// A graph that puts each text of `t` where graphs carry user text: the description, rule names,
/// a local, a board, keys, an event name, a sequence marker, text values and a parameter key.
fn text_graph(t: &Texts) -> LogicGraphDef {
    let mut def = LogicGraphDef::new();
    def.description.clone_from(&t.description);
    def.seed = 11;
    def.locals = vec![LocalDef {
        name: t.local.clone(),
        default: Literal::String(t.value.clone()),
    }];
    def.world = vec![t.board.clone()];
    let entity_key = format!("entity/{}", t.key);
    let local_key = format!("local/{}", t.local);
    let world_key = format!("world/{}/{}", t.board, t.local);
    def.rules = vec![
        rule(
            &t.rules[0],
            on(&t.event),
            Condition::Any(vec![
                Condition::Text {
                    key: entity_key.clone(),
                    value: t.value.clone(),
                },
                Condition::Not(Box::new(Condition::Has(world_key.clone()))),
                Condition::Key(local_key.clone()),
            ]),
            vec![
                act(SET, &[("key", text(&entity_key)), ("value", text(&t.value))]),
                act(
                    SET,
                    &[
                        ("key", text(&world_key)),
                        ("op", text("append")),
                        ("value", text(&t.value)),
                    ],
                ),
                act(EMIT, &[("event", text(&t.event)), ("target", bb("other"))]),
            ],
        ),
        rule(
            &t.rules[1],
            LogicEvent::BlackboardChanged {
                key: entity_key.clone(),
            },
            Condition::Always,
            vec![
                act(
                    SET,
                    &[
                        ("key", text(&local_key)),
                        ("op", text("append")),
                        ("value", text(&t.event)),
                    ],
                ),
                act(
                    "proof::Count",
                    &[
                        ("ticks", int(2)),
                        ("key", text(&t.key)),
                        (t.param.as_str(), text(&t.value)),
                    ],
                ),
            ],
        ),
        rule(
            &t.rules[2],
            LogicEvent::OnSequenceMarker {
                sequence: t.event.clone(),
                marker: t.value.clone(),
            },
            Condition::Always,
            vec![
                act("kit::GiveItem", &[("item", text(&t.value)), ("amount", int(1))]),
                act(
                    "kit::StartCountdown",
                    &[("key", text(&t.key)), ("seconds", float(0.2))],
                ),
            ],
        ),
    ];
    def
}

/// One rule per name, all on the same event, plus one long text value.
fn names_graph(names: &[&str], long_text: &str) -> LogicGraphDef {
    let mut def = LogicGraphDef::new();
    def.description = "One rule per name".to_string();
    def.rules = names
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let mut rule = rule(
                name,
                on("ping"),
                Condition::Compare {
                    key: "n".to_string(),
                    op: CompareOp::Ge,
                    value: i as f32,
                },
                vec![act(SET, &[("key", text("n")), ("op", text("increment"))])],
            );
            rule.priority = (i % 3) as i32;
            rule
        })
        .collect();
    if let Some(first) = def.rules.first_mut() {
        first
            .actions
            .push(act(SET, &[("key", text("label")), ("value", text(long_text))]));
    }
    def
}

// Pools of the synthetic graphs. The test scene's board holds these keys with the types the names
// suggest; `ghost` and `nobody` are never written, `bonus`, `evt` and `slot` only by the test script.

const RULE_NAMES: &[&str] = &[
    "tick", "on hit", "fn", "9", "rule", "self", "Ünï", "a-b", "a b", "go!",
];
const WATCHED: &[&str] = &[
    "hp",
    "n",
    "flag",
    "label",
    "local/acc",
    "world/game/score",
    "world/level/wave",
    "entity/heat",
    "counted",
];
const EVENTS: &[&str] = &[
    "ping",
    "pong",
    "hit",
    "tick2",
    "trigger_enter",
    "trigger_exit",
    "damaged",
    "healed",
    "died",
    "picked_up",
    "timer_done",
    "landed",
    "jumped",
    "fell_out",
    "game_won",
    "game_lost",
];
const EMITS: &[&str] = &["ping", "pong", "hit", "tick2", "note"];
const NUMBER_READS: &[&str] = &[
    "hp",
    "entity/heat",
    "n",
    "ammo",
    "local/acc",
    "local/f",
    "world/level/wave",
    "world/game/score",
    "event/amount",
    "event/value",
    "ghost",
    "counted",
    "flashes",
    "entity/health",
    "label",
];
const BOOL_READS: &[&str] = &["flag", "armed", "local/on", "ghost", "waited", "n", "label", "hp"];
const TEXT_READS: &[&str] = &[
    "label",
    "local/log",
    "event/name",
    "world/level/tag",
    "ghost",
    "evt",
    "n",
];
const ANY_READS: &[&str] = &[
    "hp",
    "n",
    "flag",
    "label",
    "local/acc",
    "local/f",
    "local/on",
    "local/log",
    "world/level/wave",
    "world/level/tag",
    "event/other",
    "event/amount",
    "event/value",
    "event/name",
    "ghost",
    "player",
    "bonus",
];
const TEXT_VALUES: &[&str] = &["none", "ping", "red", "", "a \"quoted\" word", "pong"];
const INT_KEYS: &[&str] = &["n", "ammo", "local/acc", "world/level/wave", "entity/n"];
const FLOAT_KEYS: &[&str] = &["hp", "heat", "local/f", "world/level/temp"];
const BOOL_KEYS: &[&str] = &["flag", "armed", "local/on"];
const TEXT_KEYS: &[&str] = &["label", "local/log", "world/level/tag"];
/// Text sources that stay short, so a name built from one (an item, a countdown, an appended word)
/// cannot grow without bound.
const SHORT_TEXTS: &[&str] = &["evt", "slot", "event/name", "ghost"];
const TARGETS: &[&str] = &["player", "other", "event/other", "nobody", "victim"];
const KIT_WEIGHTS: &[(&str, u64)] = &[
    ("kit::SetInputEnabled", 4),
    ("kit::SetMoveEnabled", 4),
    ("kit::SetSpeed", 5),
    ("kit::Teleport", 5),
    ("kit::Launch", 5),
    ("kit::MoveTo", 8),
    ("kit::FacePoint", 5),
    ("kit::SetTriggerEnabled", 4),
    ("kit::Damage", 7),
    ("kit::Heal", 6),
    ("kit::SetHealth", 5),
    ("kit::Kill", 1),
    ("kit::GiveItem", 7),
    ("kit::TakeItem", 6),
    ("kit::Wait", 9),
    ("kit::StartCountdown", 6),
    ("kit::StopCountdown", 3),
    ("kit::AddScore", 7),
    ("kit::AddLives", 4),
    ("kit::Win", 1),
    ("kit::Lose", 1),
    ("kit::Pause", 1),
];

/// Synthetic graph `index`: one to seven rules drawn from the pools above.
fn synthetic(index: u64) -> LogicGraphDef {
    let mut rng = Rng(index.wrapping_mul(0x2545_F491_4F6C_DD1D) ^ 0x5EED);
    let mut def = LogicGraphDef::new();
    def.description = format!("Synthetic graph {index}");
    def.seed = rng.draw();
    def.world = vec!["game".to_string(), "level".to_string()];
    def.locals = vec![
        local("acc", Literal::Int(0)),
        local("f", Literal::Float(0.5)),
        local("on", Literal::Bool(false)),
        local("log", Literal::String(String::new())),
    ];
    if index.is_multiple_of(5) {
        def.entity_vars = vec![
            EntityVarDef {
                name: "n".to_string(),
                default: Literal::Int(0),
            },
            EntityVarDef {
                name: "label".to_string(),
                default: Literal::String("none".to_string()),
            },
        ];
        def.world_vars = vec![WorldVarDef {
            board: "level".to_string(),
            name: "wave".to_string(),
            default: Literal::Int(1),
        }];
    }
    let bare = index % 37 == 5;
    let count = if bare { 1 } else { 1 + rng.below(7) };
    for ri in 0..count {
        let mut name = rng.pick(RULE_NAMES).to_string();
        if def.rules.iter().any(|r| r.name == name) {
            name = format!("{name}{ri}");
        }
        let event = event(&mut rng);
        let condition = if rng.chance(40) {
            Condition::Always
        } else {
            condition(&mut rng, 0)
        };
        let actions = if bare {
            Vec::new()
        } else {
            (0..1 + rng.below(4)).map(|_| action(&mut rng)).collect()
        };
        let mut rule = rule(&name, event, condition, actions);
        rule.priority = rng.below(4) as i32 - 1;
        rule.cooldown_ticks = if rng.chance(50) {
            0
        } else {
            1 + rng.below(12) as u32
        };
        def.rules.push(rule);
    }
    if index % 8 == 3 {
        // Two rules that keep each other going: each event is delivered on the tick after its emit.
        def.rules.push(rule(
            "ping pair",
            on("ping"),
            Condition::Always,
            vec![act(EMIT, &[("event", text("pong"))])],
        ));
        def.rules.push(rule(
            "pong pair",
            on("pong"),
            Condition::Always,
            vec![
                act(EMIT, &[("event", text("ping"))]),
                act(SET, &[("key", text("local/acc")), ("op", text("increment"))]),
            ],
        ));
    }
    def
}

fn local(name: &str, default: Literal) -> LocalDef {
    LocalDef {
        name: name.to_string(),
        default,
    }
}

fn event(rng: &mut Rng) -> LogicEvent {
    match rng.below(100) {
        0..10 => LogicEvent::Start,
        10..40 => LogicEvent::Timer {
            every_ticks: 1 + rng.below(9) as u32,
            jitter_ticks: rng.below(4) as u32,
        },
        40..55 => LogicEvent::BlackboardChanged {
            key: rng.pick(WATCHED).to_string(),
        },
        55..85 => on(rng.pick(EVENTS)),
        85..90 => LogicEvent::OnSequenceMarker {
            sequence: "intro".to_string(),
            marker: rng.pick(&["beat", "end"]).to_string(),
        },
        90..95 => LogicEvent::OnNetMessage {
            message: rng.pick(&["hello", "sync"]).to_string(),
        },
        _ => LogicEvent::InputAction {
            action: rng.pick(&["jump", "fire"]).to_string(),
        },
    }
}

/// A number for a comparison or a value: whole and fractional, both zeros, and one whose shortest
/// decimal form is long.
fn number(rng: &mut Rng) -> f32 {
    let numbers = [
        0.0,
        1.0,
        -1.0,
        0.5,
        2.0,
        3.0,
        10.0,
        50.0,
        100.0,
        -0.0,
        0.001,
        0.1,
        16_777_216.0,
        f32::from_bits(0x4049_0FDB),
    ];
    rng.pick(&numbers)
}

fn compare_op(rng: &mut Rng) -> CompareOp {
    rng.pick(&[
        CompareOp::Lt,
        CompareOp::Le,
        CompareOp::Eq,
        CompareOp::Ne,
        CompareOp::Ge,
        CompareOp::Gt,
    ])
}

/// A condition tree at most four levels deep; now and then a wide `All` or `Any`.
fn condition(rng: &mut Rng, depth: u32) -> Condition {
    if depth >= 3 || rng.chance(55) {
        return match rng.below(5) {
            0 => Condition::Always,
            1 => Condition::Key(rng.pick(BOOL_READS).to_string()),
            2 => Condition::Has(rng.pick(ANY_READS).to_string()),
            3 => Condition::Compare {
                key: rng.pick(NUMBER_READS).to_string(),
                op: compare_op(rng),
                value: number(rng),
            },
            _ => Condition::Text {
                key: rng.pick(TEXT_READS).to_string(),
                value: rng.pick(TEXT_VALUES).to_string(),
            },
        };
    }
    let children = if rng.chance(6) {
        9 + rng.below(3)
    } else {
        rng.below(4)
    };
    match rng.below(3) {
        0 => Condition::Not(Box::new(condition(rng, depth + 1))),
        1 => Condition::All((0..children).map(|_| condition(rng, depth + 1)).collect()),
        _ => Condition::Any((0..children).map(|_| condition(rng, depth + 1)).collect()),
    }
}

fn action(rng: &mut Rng) -> ActionDef {
    match rng.below(100) {
        0..35 => set_action(rng),
        35..50 => emit_action(rng),
        50..54 => toggle_action(rng),
        54..84 => kit_action(rng),
        _ => proof_action(rng),
    }
}

/// A blackboard write that fits its key's type, or copies a value of any type from another key.
/// Amounts added by reference come from `bonus`, which only the test script writes, so no value
/// can double from tick to tick.
fn set_action(rng: &mut Rng) -> ActionDef {
    let small = rng.below(7) as i64 - 2;
    let copy = bb(rng.pick(ANY_READS));
    if rng.chance(10) {
        return act(
            SET,
            &[
                ("key", bb("slot")),
                ("value", if rng.chance(50) { copy } else { int(small) }),
            ],
        );
    }
    match rng.below(4) {
        0 => {
            let key = text(rng.pick(INT_KEYS));
            match rng.below(5) {
                0 => act(SET, &[("key", key), ("value", int(small))]),
                1 => act(SET, &[("key", key), ("op", text("increment"))]),
                2 => act(
                    SET,
                    &[("key", key), ("op", text("increment")), ("value", int(small))],
                ),
                3 => act(
                    SET,
                    &[("key", key), ("op", text("increment")), ("value", bb("bonus"))],
                ),
                _ => act(SET, &[("key", key), ("value", copy)]),
            }
        }
        1 => {
            let key = text(rng.pick(FLOAT_KEYS));
            match rng.below(4) {
                0 => act(SET, &[("key", key), ("value", float(number(rng)))]),
                1 => act(
                    SET,
                    &[
                        ("key", key),
                        ("op", text("increment")),
                        ("value", float(number(rng))),
                    ],
                ),
                2 => act(
                    SET,
                    &[("key", key), ("op", text("increment")), ("value", bb("bonus"))],
                ),
                _ => act(SET, &[("key", key), ("value", copy)]),
            }
        }
        2 => {
            let key = text(rng.pick(BOOL_KEYS));
            if rng.chance(70) {
                act(SET, &[("key", key), ("value", flag(rng.chance(50)))])
            } else {
                act(SET, &[("key", key), ("value", copy)])
            }
        }
        _ => {
            let key = text(rng.pick(TEXT_KEYS));
            match rng.below(4) {
                0 => act(SET, &[("key", key), ("value", text(rng.pick(TEXT_VALUES)))]),
                1 => act(
                    SET,
                    &[
                        ("key", key),
                        ("op", text("append")),
                        ("value", text(rng.pick(TEXT_VALUES))),
                    ],
                ),
                2 => act(
                    SET,
                    &[
                        ("key", key),
                        ("op", text("append")),
                        ("value", bb(rng.pick(SHORT_TEXTS))),
                    ],
                ),
                _ => act(SET, &[("key", key), ("value", copy)]),
            }
        }
    }
}

fn emit_action(rng: &mut Rng) -> ActionDef {
    let event = if rng.chance(25) {
        bb("evt")
    } else {
        text(rng.pick(EMITS))
    };
    if rng.chance(40) {
        act(EMIT, &[("event", event)])
    } else {
        act(EMIT, &[("event", event), ("target", bb(rng.pick(TARGETS)))])
    }
}

/// Enables or disables another entity (never the graph's own, which would stop the graph).
fn toggle_action(rng: &mut Rng) -> ActionDef {
    let task = if rng.chance(50) {
        "logic::EnableEntity"
    } else {
        "logic::DisableEntity"
    };
    act(task, &[("target", bb(rng.pick(&["other", "nobody", "victim"])))])
}

/// The parameters of one kit action: each is a fixed value of the documented kind, a fixed value of
/// another kind, a reference, or left out.
struct Params<'a> {
    rng: &'a mut Rng,
    set: Vec<(&'static str, Binding)>,
}

impl Params<'_> {
    fn put(&mut self, key: &'static str, value: Binding) {
        if !self.rng.chance(12) {
            self.set.push((key, value));
        }
    }

    fn number(&mut self, key: &'static str, values: &[f32]) {
        let value = match self.rng.below(20) {
            0..12 => float(self.rng.pick(values)),
            12..15 => int(self.rng.below(4) as i64),
            15..18 => bb(self.rng.pick(NUMBER_READS)),
            18 => text("fast"),
            _ => flag(true),
        };
        self.put(key, value);
    }

    fn flag(&mut self, key: &'static str) {
        let value = match self.rng.below(10) {
            0..5 => flag(self.rng.chance(50)),
            5..8 => bb(self.rng.pick(BOOL_READS)),
            8 => int(1),
            _ => text("yes"),
        };
        self.put(key, value);
    }

    fn count(&mut self, key: &'static str) {
        let value = match self.rng.below(20) {
            0..12 => int(self.rng.below(7) as i64 - 2),
            12..15 => float(2.5),
            15..18 => bb("bonus"),
            18 => text("many"),
            _ => bb("ghost"),
        };
        self.put(key, value);
    }

    fn name(&mut self, key: &'static str, names: &[&str]) {
        let value = match self.rng.below(10) {
            0..7 => text(self.rng.pick(names)),
            7..9 => bb(self.rng.pick(SHORT_TEXTS)),
            _ => int(3),
        };
        self.put(key, value);
    }

    fn entity(&mut self, key: &'static str) {
        if self.rng.chance(55) {
            let value = if self.rng.chance(8) {
                text("someone")
            } else {
                bb(self.rng.pick(TARGETS))
            };
            self.put(key, value);
        }
    }

    /// A point: another entity's place, or coordinates.
    fn point(&mut self) {
        if self.rng.chance(45) {
            let value = bb(self
                .rng
                .pick(&["player", "other", "event/other", "nobody", "home", "n"]));
            self.put("to", value);
        } else {
            self.number("x", &[0.0, 1.0, -2.0, 4.5]);
            self.number("y", &[0.0, 1.0, 3.0, -30.0]);
            self.number("z", &[0.0, -1.0, 2.0, 6.25]);
        }
    }
}

fn kit_action(rng: &mut Rng) -> ActionDef {
    let total: u64 = KIT_WEIGHTS.iter().map(|(_, weight)| weight).sum();
    let mut left = rng.below(total);
    let mut task = KIT_WEIGHTS[0].0;
    for (path, weight) in KIT_WEIGHTS {
        if left < *weight {
            task = *path;
            break;
        }
        left -= weight;
    }
    let mut p = Params { rng, set: Vec::new() };
    match task {
        "kit::SetInputEnabled" | "kit::SetMoveEnabled" | "kit::SetTriggerEnabled" => {
            p.flag("enabled");
            p.entity("target");
        }
        "kit::SetSpeed" => {
            p.number("speed", &[0.0, 2.0, 5.0, 7.5]);
            p.entity("target");
        }
        "kit::Teleport" | "kit::FacePoint" => {
            p.point();
            p.entity("target");
        }
        "kit::Launch" => {
            p.number("x", &[0.0, 1.0, -2.0]);
            p.number("y", &[0.0, 4.0, 10.0]);
            p.number("z", &[0.0, 0.5]);
            p.entity("target");
        }
        "kit::MoveTo" => {
            p.point();
            p.number("speed", &[1.0, 3.0, 8.0, 0.0]);
            p.entity("target");
        }
        "kit::Damage" => {
            p.number("amount", &[1.0, 5.0, 12.5, 0.0, -3.0]);
            p.entity("target");
            p.entity("source");
        }
        "kit::Heal" => {
            p.number("amount", &[1.0, 4.0, 20.0, 0.0]);
            p.entity("target");
        }
        "kit::SetHealth" => {
            p.number("value", &[0.0, 1.0, 35.0, 100.0, 500.0]);
            p.entity("target");
        }
        "kit::Kill" => {
            p.entity("target");
            p.entity("source");
        }
        "kit::GiveItem" | "kit::TakeItem" => {
            p.name("item", &["coin", "key", "gem", ""]);
            p.count("amount");
            p.entity("target");
        }
        "kit::Wait" => p.number("seconds", &[0.0, 0.02, 0.05, 0.1, 0.25]),
        "kit::StartCountdown" => {
            p.name("key", &["round", "bomb", "timer"]);
            p.number("seconds", &[0.05, 0.2, 0.5, 0.0]);
            p.entity("target");
        }
        "kit::StopCountdown" => p.name("key", &["round", "bomb", "timer"]),
        "kit::AddScore" | "kit::AddLives" => p.count("amount"),
        "kit::Pause" => p.flag("paused"),
        _ => {}
    }
    act(task, &p.set)
}

/// A task that ejects by path: several ticks long, presentation, failing, or the format example's.
fn proof_action(rng: &mut Rng) -> ActionDef {
    match rng.below(10) {
        0..5 => {
            let mut set = vec![
                ("ticks", int(1 + rng.below(5) as i64)),
                ("by", int(1 + rng.below(3) as i64)),
            ];
            if rng.chance(40) {
                set.push(("key", text(rng.pick(&["counted", "n", "tally"]))));
            }
            act("proof::Count", &set)
        }
        5..8 => act("proof::Flash", &[]),
        8 => act("proof::Fail", &[]),
        _ => act("game::OpenDoor", &[("speed", bb("local/f"))]),
    }
}
