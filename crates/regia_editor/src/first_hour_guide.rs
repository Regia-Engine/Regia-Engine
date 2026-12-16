// SPDX-License-Identifier: MPL-2.0
//! The guided first-hour walk-through (`book/agents/first-hour-guide.md`,
//! `book/user-guide/editor-guide/first-hour-guide.md`, ADR-13133, ADR-13689).
//!
//! A fixed list of [`STEPS`] builds a small level: a new level, a floor, a few blocks, a moved
//! block, a light, a player start, a save and a play session. Each step names the control or panel
//! the walk-through highlights ([`GuideTarget`]) and a completion check ([`StepCheck`]) that reads
//! the open level. When the current step's check passes the guide marks it done and moves on, so the
//! person builds the level with the ordinary editor tools and the guide only follows along.
//!
//! The guide's progress is view state in the [`FirstHourGuide`] resource: starting, moving between
//! steps, skipping and dismissing the finished banner never push onto the undo stack, and the level
//! edits the person makes are the ordinary undoable commands of the tools they use.
//!
//! [`tick`] re-runs the current step's check only when a cheap signature of the editor changes (the
//! open level, its saved path, the undo revision, the dirty flag, play mode and the spawned entity
//! count), so an idle frame costs one signature read.
//!
//! [`begin_frame`], [`note_action_rect`], [`note_menu_rect`], [`note_panel_rect`] and [`show`]
//! track the single active highlight target per frame, paint its outline in the theme's info
//! accent, draw the floating step panel and handle its keyboard controls (`Alt+N` next, `Alt+B`
//! back, `Escape` skip or close when not playing).
//!
//! `editor.first_hour { action: "steps" | "status" | "start" | "next" | "back" | "skip" }` drives
//! the same state for agents.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::player::PlayerStart;
use regia_render::{DirectionalLight, PointLight, Primitive, RectLight, SpotLight, TubeLight};
use regia_scene::level::LevelId;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::agent_parity as parity;
use crate::command::UndoStack;
use crate::l10n::EdStr;
use crate::level_io::OpenLevel;
use crate::pie::PieStatus;
use crate::theme;

/// Stroke width of the highlighted control outline, in logical points.
pub const HIGHLIGHT_STROKE_WIDTH: f32 = 2.5;

/// What a step highlights while it is current.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuideTarget {
    /// A registered editor action (`crate::agent_parity` id, such as `file.new_level`): the menu
    /// item or button that runs it.
    Action(&'static str),
    /// A dock panel by its layout id (`viewport`, `inspector`).
    Panel(&'static str),
}

impl GuideTarget {
    /// `action` or `panel`.
    #[must_use]
    pub fn kind(self) -> &'static str {
        match self {
            Self::Action(_) => "action",
            Self::Panel(_) => "panel",
        }
    }

    /// The action id or panel id.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Action(id) | Self::Panel(id) => id,
        }
    }
}

/// How the guide decides a step is done. Counting checks compare against the count recorded when
/// the step became current, so content that was already in the level does not count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepCheck {
    /// The open level is a different level from the one open when the step started.
    NewLevel,
    /// At least this many more shapes ([`Primitive`] entities) than at the step's start.
    ShapesAdded(usize),
    /// A shape that existed at the step's start has a different position.
    MovedShape,
    /// More lights (directional, point, spot, rect or tube) than at the step's start.
    LightAdded,
    /// More player starts than at the step's start.
    PlayerStartAdded,
    /// The level has a file and no unsaved changes.
    LevelSaved,
    /// A play session is running.
    Playing,
}

/// One step of the walk-through.
#[derive(Clone, Copy, Debug)]
pub struct GuideStep {
    /// Stable id (`new_level`, `floor`, ...), used by the agent method and the tests.
    pub id: &'static str,
    /// Short title.
    pub title: EdStr,
    /// What to do, one or two sentences.
    pub body: EdStr,
    /// The control or panel to highlight.
    pub target: GuideTarget,
    /// When the step counts as done.
    pub check: StepCheck,
}

/// The walk-through, in order.
pub const STEPS: &[GuideStep] = &[
    GuideStep {
        id: "new_level",
        title: ed_str!("ed-first-hour-guide-new-level-title", "Start a new level"),
        body: ed_str!(
            "ed-first-hour-guide-new-level-body",
            "Choose File > New level and pick the empty template. The guide builds on this level."
        ),
        target: GuideTarget::Action("file.new_level"),
        check: StepCheck::NewLevel,
    },
    GuideStep {
        id: "floor",
        title: ed_str!("ed-first-hour-guide-floor-title", "Add a floor"),
        body: ed_str!(
            "ed-first-hour-guide-floor-body",
            "Open the Create menu and add a shape. Scale it in the Inspector so it is wide and flat."
        ),
        target: GuideTarget::Action("create.shape"),
        check: StepCheck::ShapesAdded(1),
    },
    GuideStep {
        id: "blocks",
        title: ed_str!("ed-first-hour-guide-blocks-title", "Add three blocks"),
        body: ed_str!(
            "ed-first-hour-guide-blocks-body",
            "Add three more shapes. They are the walls and steps of your level."
        ),
        target: GuideTarget::Action("create.shape"),
        check: StepCheck::ShapesAdded(3),
    },
    GuideStep {
        id: "move",
        title: ed_str!("ed-first-hour-guide-move-title", "Move a block"),
        body: ed_str!(
            "ed-first-hour-guide-move-body",
            "Select a block in the viewport and drag the move gizmo, or type a new position in the Inspector."
        ),
        target: GuideTarget::Panel("viewport"),
        check: StepCheck::MovedShape,
    },
    GuideStep {
        id: "light",
        title: ed_str!("ed-first-hour-guide-light-title", "Light the level"),
        body: ed_str!(
            "ed-first-hour-guide-light-body",
            "Open the Create menu and add a point light above the blocks."
        ),
        target: GuideTarget::Action("create.point_light"),
        check: StepCheck::LightAdded,
    },
    GuideStep {
        id: "player_start",
        title: ed_str!("ed-first-hour-guide-player-start-title", "Place a player start"),
        body: ed_str!(
            "ed-first-hour-guide-player-start-body",
            "Add a player start on the floor. Play begins where it stands."
        ),
        target: GuideTarget::Action("create.player_start"),
        check: StepCheck::PlayerStartAdded,
    },
    GuideStep {
        id: "save",
        title: ed_str!("ed-first-hour-guide-save-title", "Save the level"),
        body: ed_str!(
            "ed-first-hour-guide-save-body",
            "Choose File > Save level and give the level a name."
        ),
        target: GuideTarget::Action("file.save_level"),
        check: StepCheck::LevelSaved,
    },
    GuideStep {
        id: "play",
        title: ed_str!("ed-first-hour-guide-play-title", "Play it"),
        body: ed_str!(
            "ed-first-hour-guide-play-body",
            "Press Play to walk around your level. Press Escape or Stop to come back to editing."
        ),
        target: GuideTarget::Action("play.play"),
        check: StepCheck::Playing,
    },
];

/// The index of the step with this id.
#[must_use]
pub fn step_index(id: &str) -> Option<usize> {
    STEPS.iter().position(|step| step.id == id)
}

/// Where a step stands in the current run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StepState {
    /// Not reached yet.
    #[default]
    Pending,
    /// The step the guide is showing.
    Current,
    /// Its check passed.
    Done,
    /// The person moved past it before its check passed.
    Skipped,
}

impl StepState {
    /// The name the agent method reports.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Current => "current",
            Self::Done => "done",
            Self::Skipped => "skipped",
        }
    }
}

/// Where the walk-through was started from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuideSource {
    /// The Help menu.
    HelpMenu,
    /// The samples browser.
    Samples,
    /// An agent call.
    Agent,
}

impl GuideSource {
    /// The name the agent method takes and reports.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HelpMenu => "help_menu",
            Self::Samples => "samples",
            Self::Agent => "agent",
        }
    }

    /// The source with this name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::HelpMenu, Self::Samples, Self::Agent]
            .into_iter()
            .find(|source| source.as_str() == name)
    }
}

/// How the last run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuideEnd {
    /// The last step was reached and passed or moved past.
    Finished,
    /// The person skipped the rest of the walk-through.
    Skipped,
}

impl GuideEnd {
    /// The name the agent method reports.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Skipped => "skipped",
        }
    }
}

/// Why a guide operation was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuideError {
    /// `next`, `back` or `skip` while no walk-through is running.
    NotRunning,
    /// `back` on the first step.
    AtFirstStep,
}

impl GuideError {
    /// The agent error code.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::NotRunning => "guide_not_running",
            Self::AtFirstStep => "guide_at_first_step",
        }
    }

    /// The agent error.
    #[must_use]
    pub fn rpc(self) -> RpcError {
        let message = match self {
            Self::NotRunning => "no guided walk-through is running",
            Self::AtFirstStep => "the walk-through is on its first step",
        };
        RpcError::new(
            INVALID_PARAMS,
            self.code(),
            message,
            "start one with editor.first_hour { action: \"start\" }; read editor.first_hour { action: \"status\" }",
        )
    }
}

/// The most shapes whose positions the move step records; a larger level checks the first ones.
const MAX_TRACKED_SHAPES: usize = 4096;

/// What the counting checks compare against, recorded when a step becomes current.
#[derive(Clone, Debug, Default, PartialEq)]
struct Baseline {
    level: Option<LevelId>,
    shapes: usize,
    lights: usize,
    player_starts: usize,
    positions: Vec<(Entity, [f32; 3])>,
}

/// The editor state the checks read; the checks re-run only when it changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Signature {
    level: Option<LevelId>,
    saved_path: bool,
    undo_revision: u64,
    dirty: bool,
    playing: bool,
    spawned: u64,
    allocated: u32,
}

/// The walk-through's progress (view state: never on the undo stack).
#[derive(Resource, Clone, Debug)]
pub struct FirstHourGuide {
    active: bool,
    current: usize,
    states: Vec<StepState>,
    source: Option<GuideSource>,
    ended: Option<GuideEnd>,
    dismissed: bool,
    highlight_rect: Option<egui::Rect>,
    baseline: Baseline,
    signature: Option<Signature>,
    checks_run: u64,
}

impl Default for FirstHourGuide {
    fn default() -> Self {
        Self {
            active: false,
            current: 0,
            states: vec![StepState::Pending; STEPS.len()],
            source: None,
            ended: None,
            dismissed: true,
            highlight_rect: None,
            baseline: Baseline::default(),
            signature: None,
            checks_run: 0,
        }
    }
}

impl FirstHourGuide {
    /// Whether a walk-through is running.
    #[must_use]
    pub fn active(&self) -> bool {
        self.active
    }

    /// The step being shown, while one is running.
    #[must_use]
    pub fn current_step(&self) -> Option<&'static GuideStep> {
        if self.active {
            STEPS.get(self.current)
        } else {
            None
        }
    }

    /// The index of the step being shown, while one is running.
    #[must_use]
    pub fn current_index(&self) -> Option<usize> {
        self.active.then_some(self.current)
    }

    /// Each step's state, in [`STEPS`] order.
    #[must_use]
    pub fn states(&self) -> &[StepState] {
        &self.states
    }

    /// Where the current or last run was started from.
    #[must_use]
    pub fn source(&self) -> Option<GuideSource> {
        self.source
    }

    /// How the last run ended; `None` while one runs or before the first.
    #[must_use]
    pub fn ended(&self) -> Option<GuideEnd> {
        self.ended
    }

    /// How many times a step check has run since the guide was created (the per-frame cost
    /// measure: it grows only when the editor state the checks read changes).
    #[must_use]
    pub fn checks_run(&self) -> u64 {
        self.checks_run
    }

    /// The highlight target of the current step, while one is running.
    #[must_use]
    pub fn highlight(&self) -> Option<GuideTarget> {
        self.current_step().map(|step| step.target)
    }

    /// Whether the step panel (or its finished/skipped summary banner) should be drawn.
    #[must_use]
    pub fn panel_visible(&self) -> bool {
        self.active || (self.ended.is_some() && !self.dismissed)
    }

    /// The screen rectangle highlighted on the last UI pass, in logical points.
    #[must_use]
    pub fn highlight_rect(&self) -> Option<egui::Rect> {
        self.highlight_rect
    }
}

fn count<C: Component>(world: &mut World) -> usize {
    world.query_filtered::<(), With<C>>().iter(world).count()
}

fn light_count(world: &mut World) -> usize {
    count::<DirectionalLight>(world)
        + count::<PointLight>(world)
        + count::<SpotLight>(world)
        + count::<RectLight>(world)
        + count::<TubeLight>(world)
}

fn shape_positions(world: &mut World) -> Vec<(Entity, [f32; 3])> {
    world
        .query_filtered::<(Entity, &Transform), With<Primitive>>()
        .iter(world)
        .take(MAX_TRACKED_SHAPES)
        .map(|(entity, transform)| (entity, transform.translation.to_array()))
        .collect()
}

fn signature(world: &World) -> Signature {
    let open = world.get_resource::<OpenLevel>();
    let undo = world.get_resource::<UndoStack>();
    Signature {
        level: open.map(|open| open.id),
        saved_path: open.is_some_and(|open| open.path.is_some()),
        undo_revision: undo.map_or(0, UndoStack::revision),
        dirty: undo.is_some_and(UndoStack::is_dirty),
        playing: world
            .get_resource::<PieStatus>()
            .is_some_and(|status| status.mode.is_some()),
        spawned: world
            .archetypes()
            .iter()
            .map(|archetype| u64::from(archetype.len()))
            .sum(),
        allocated: world.entities().len(),
    }
}

fn baseline(world: &mut World, check: StepCheck) -> Baseline {
    let mut base = Baseline {
        level: world.get_resource::<OpenLevel>().map(|open| open.id),
        ..Baseline::default()
    };
    match check {
        StepCheck::NewLevel | StepCheck::LevelSaved | StepCheck::Playing => {}
        StepCheck::ShapesAdded(_) => base.shapes = count::<Primitive>(world),
        StepCheck::MovedShape => base.positions = shape_positions(world),
        StepCheck::LightAdded => base.lights = light_count(world),
        StepCheck::PlayerStartAdded => base.player_starts = count::<PlayerStart>(world),
    }
    base
}

fn passes(world: &mut World, check: StepCheck, base: &Baseline) -> bool {
    match check {
        StepCheck::NewLevel => {
            let now = world.get_resource::<OpenLevel>().map(|open| open.id);
            now.is_some() && now != base.level
        }
        StepCheck::ShapesAdded(more) => count::<Primitive>(world) >= base.shapes + more,
        StepCheck::MovedShape => base.positions.iter().any(|(entity, before)| {
            world.get::<Transform>(*entity).is_some_and(|transform| {
                let now = transform.translation.to_array();
                now.iter().zip(before).any(|(a, b)| (a - b).abs() > 1.0e-4)
            })
        }),
        StepCheck::LightAdded => light_count(world) > base.lights,
        StepCheck::PlayerStartAdded => count::<PlayerStart>(world) > base.player_starts,
        StepCheck::LevelSaved => {
            let saved = world
                .get_resource::<OpenLevel>()
                .is_some_and(|open| open.path.is_some());
            let dirty = world.get_resource::<UndoStack>().is_some_and(UndoStack::is_dirty);
            saved && !dirty
        }
        StepCheck::Playing => world
            .get_resource::<PieStatus>()
            .is_some_and(|status| status.mode.is_some()),
    }
}

/// Makes step `index` current and records its baseline (or ends the run past the last step).
fn enter(world: &mut World, mut guide: FirstHourGuide, index: usize) -> FirstHourGuide {
    if index >= STEPS.len() {
        guide.active = false;
        guide.ended = Some(GuideEnd::Finished);
        guide.highlight_rect = None;
        guide.signature = None;
        return guide;
    }
    guide.current = index;
    guide.states[index] = StepState::Current;
    guide.baseline = baseline(world, STEPS[index].check);
    // Force one check on the next tick: a step whose state already holds (a saved level) passes.
    guide.signature = None;
    guide
}

fn take(world: &mut World) -> FirstHourGuide {
    world.remove_resource::<FirstHourGuide>().unwrap_or_default()
}

/// Starts (or restarts) the walk-through on its first step.
pub fn start(world: &mut World, source: GuideSource) {
    let mut guide = take(world);
    guide.states = vec![StepState::Pending; STEPS.len()];
    guide.active = true;
    guide.source = Some(source);
    guide.ended = None;
    guide.dismissed = false;
    guide.highlight_rect = None;
    let guide = enter(world, guide, 0);
    world.insert_resource(guide);
}

/// Moves to the next step. The current step is marked skipped unless its check already passed.
/// Past the last step the run ends as finished.
///
/// # Errors
/// [`GuideError::NotRunning`] when no walk-through is running.
pub fn next(world: &mut World) -> Result<(), GuideError> {
    let mut guide = take(world);
    if !guide.active {
        world.insert_resource(guide);
        return Err(GuideError::NotRunning);
    }
    let index = guide.current;
    let done = passes(world, STEPS[index].check, &guide.baseline);
    guide.states[index] = if done { StepState::Done } else { StepState::Skipped };
    let guide = enter(world, guide, index + 1);
    world.insert_resource(guide);
    Ok(())
}

/// Goes back one step: the previous step becomes current again with a fresh baseline, and the
/// step that was current returns to pending.
///
/// # Errors
/// [`GuideError::NotRunning`] when no walk-through is running, [`GuideError::AtFirstStep`] on the
/// first step.
pub fn back(world: &mut World) -> Result<(), GuideError> {
    let mut guide = take(world);
    let refusal = if !guide.active {
        Some(GuideError::NotRunning)
    } else if guide.current == 0 {
        Some(GuideError::AtFirstStep)
    } else {
        None
    };
    if let Some(err) = refusal {
        world.insert_resource(guide);
        return Err(err);
    }
    let index = guide.current;
    guide.states[index] = StepState::Pending;
    let guide = enter(world, guide, index - 1);
    world.insert_resource(guide);
    Ok(())
}

/// Ends the walk-through early; the steps not reached stay pending.
///
/// # Errors
/// [`GuideError::NotRunning`] when no walk-through is running.
pub fn skip(world: &mut World) -> Result<(), GuideError> {
    let Some(mut guide) = world.get_resource_mut::<FirstHourGuide>() else {
        return Err(GuideError::NotRunning);
    };
    if !guide.active {
        return Err(GuideError::NotRunning);
    }
    let index = guide.current;
    guide.states[index] = StepState::Skipped;
    guide.active = false;
    guide.ended = Some(GuideEnd::Skipped);
    guide.highlight_rect = None;
    guide.signature = None;
    Ok(())
}

/// Dismisses the finished or skipped summary banner. View state: never touches the undo stack.
pub fn dismiss(world: &mut World) {
    if let Some(mut guide) = world.get_resource_mut::<FirstHourGuide>() {
        guide.dismissed = true;
        guide.highlight_rect = None;
    }
}

/// Whether the walk-through panel claims a bare `Escape` press before the editor window closes.
/// Returns `false` while a play session runs so `Escape` always stops play first.
#[must_use]
pub fn wants_escape(world: &World) -> bool {
    let playing = world
        .get_resource::<PieStatus>()
        .is_some_and(|status| status.mode.is_some());
    !playing
        && world
            .get_resource::<FirstHourGuide>()
            .is_some_and(FirstHourGuide::panel_visible)
}

/// Single-target highlight tracker kept in egui's temporary per-frame data while a run is active.
#[derive(Clone, Copy, Debug)]
struct HighlightTracker {
    target: GuideTarget,
    fallback_menu: Option<&'static str>,
    exact_menu: Option<&'static str>,
    exact_rect: Option<(egui::Rect, egui::LayerId)>,
    exact_from_action: bool,
    fallback_rect: Option<(egui::Rect, egui::LayerId)>,
}

fn tracker_id() -> egui::Id {
    egui::Id::new("regia_editor::first_hour_guide::highlight")
}

fn handled_frame_id() -> egui::Id {
    egui::Id::new("regia_editor::first_hour_guide::handled_frame")
}

fn fallback_menu_for_panel(panel: &str) -> Option<&'static str> {
    match panel {
        "shell.file" => Some("File"),
        "shell.create" => Some("Create"),
        "shell.edit" => Some("Edit"),
        "shell.object" => Some("Object"),
        "shell.view" => Some("View"),
        "shell.tools" => Some("Tools"),
        "shell.prefab_menu" => Some("Prefab"),
        "shell.sequence" => Some("Sequence"),
        "shell.play" => Some("Play"),
        "shell.help" => Some("Help"),
        "shell.window" => Some("Window"),
        _ => None,
    }
}

fn tracker_for(target: GuideTarget) -> HighlightTracker {
    let (fallback_menu, exact_menu) = match target {
        GuideTarget::Action(id) => {
            let fallback = parity::ACTIONS
                .iter()
                .find(|action| action.id == id)
                .and_then(|action| fallback_menu_for_panel(action.panel));
            let exact = (id == parity::CREATE_SHAPE.id).then_some(parity::CREATE_SHAPE.label);
            (fallback, exact)
        }
        GuideTarget::Panel(_) => (None, None),
    };
    HighlightTracker {
        target,
        fallback_menu,
        exact_menu,
        exact_rect: None,
        exact_from_action: false,
        fallback_rect: None,
    }
}

/// Prepares the per-frame highlight tracker for `world`'s active step. Call once at the start of
/// each editor shell UI pass; O(1) and a no-op when no walk-through is active.
pub fn begin_frame(ctx: &egui::Context, world: &World) {
    let target = world
        .get_resource::<FirstHourGuide>()
        .and_then(FirstHourGuide::highlight);
    match target {
        Some(target) => {
            ctx.data_mut(|data| data.insert_temp(tracker_id(), tracker_for(target)));
        }
        None => {
            let present = ctx.data(|data| data.get_temp::<HighlightTracker>(tracker_id()).is_some());
            if present {
                ctx.data_mut(|data| data.remove::<HighlightTracker>(tracker_id()));
            }
        }
    }
}

/// Records the screen rectangle of a registered action widget if it matches the active highlight
/// target. O(1); returns immediately when no walk-through is running.
pub fn note_action_rect(ctx: &egui::Context, action_id: &str, rect: egui::Rect, layer: egui::LayerId) {
    if !rect.is_positive() {
        return;
    }
    let Some(mut tracker) = ctx.data(|data| data.get_temp::<HighlightTracker>(tracker_id())) else {
        return;
    };
    if !matches!(tracker.target, GuideTarget::Action(id) if id == action_id) {
        return;
    }
    match tracker.exact_rect {
        Some((existing, existing_layer))
            if tracker.exact_from_action
                && existing_layer == layer
                && action_id == parity::CREATE_SHAPE.id =>
        {
            tracker.exact_rect = Some((existing.union(rect), layer));
        }
        Some((_, existing_layer)) if tracker.exact_from_action && layer.order < existing_layer.order => {}
        _ => {
            tracker.exact_rect = Some((rect, layer));
            tracker.exact_from_action = true;
        }
    }
    ctx.data_mut(|data| data.insert_temp(tracker_id(), tracker));
}

/// Records the screen rectangle of a menu-bar header or submenu button if the active highlight
/// target lives inside it. O(1); returns immediately when no walk-through is running.
pub fn note_menu_rect(ctx: &egui::Context, title: &str, rect: egui::Rect, layer: egui::LayerId) {
    if !rect.is_positive() {
        return;
    }
    let Some(mut tracker) = ctx.data(|data| data.get_temp::<HighlightTracker>(tracker_id())) else {
        return;
    };
    if tracker.exact_menu == Some(title) && !tracker.exact_from_action {
        tracker.exact_rect = Some((rect, layer));
        ctx.data_mut(|data| data.insert_temp(tracker_id(), tracker));
    } else if tracker.fallback_menu == Some(title) {
        tracker.fallback_rect = Some((rect, layer));
        ctx.data_mut(|data| data.insert_temp(tracker_id(), tracker));
    }
}

/// Records the screen rectangle of a dock panel if it is the active highlight target. O(1);
/// returns immediately when no walk-through is running.
pub fn note_panel_rect(ctx: &egui::Context, panel_id: &str, rect: egui::Rect, layer: egui::LayerId) {
    if !rect.is_positive() {
        return;
    }
    let Some(mut tracker) = ctx.data(|data| data.get_temp::<HighlightTracker>(tracker_id())) else {
        return;
    };
    if !matches!(tracker.target, GuideTarget::Panel(id) if id == panel_id) {
        return;
    }
    tracker.exact_rect = Some((rect, layer));
    tracker.exact_from_action = true;
    ctx.data_mut(|data| data.insert_temp(tracker_id(), tracker));
}

fn target_display_name(target: GuideTarget) -> String {
    match target {
        GuideTarget::Action(id) => {
            if let Some(action) = parity::ACTIONS.iter().find(|action| action.id == id) {
                let label = action.label_text();
                if let Some(menu) = fallback_menu_for_panel(action.panel) {
                    format!("{} > {}", crate::menus::menu_title_text(menu), label)
                } else {
                    label
                }
            } else {
                id.to_owned()
            }
        }
        GuideTarget::Panel(id) => crate::editor_layout::BUILT_IN_PANELS
            .iter()
            .copied()
            .find(|panel| panel.id() == id)
            .map_or_else(|| id.to_owned(), crate::shell::Panel::display_title),
    }
}

fn set_highlight_rect(world: &mut World, rect: Option<egui::Rect>) {
    let changed = world
        .get_resource::<FirstHourGuide>()
        .is_some_and(|guide| guide.highlight_rect != rect);
    if changed && let Some(mut guide) = world.get_resource_mut::<FirstHourGuide>() {
        guide.highlight_rect = rect;
    }
}

fn claim_frame_action(ctx: &egui::Context) -> bool {
    let frame = ctx.cumulative_frame_nr();
    let last = ctx.data(|data| data.get_temp::<u64>(handled_frame_id()));
    if last == Some(frame) {
        return false;
    }
    ctx.data_mut(|data| data.insert_temp(handled_frame_id(), frame));
    true
}

fn paint_highlight(ctx: &egui::Context, world: &mut World, target: GuideTarget) {
    let resolved = ctx
        .data(|data| data.get_temp::<HighlightTracker>(tracker_id()))
        .and_then(|tracker| tracker.exact_rect.or(tracker.fallback_rect));
    let Some((rect, layer)) = resolved else {
        set_highlight_rect(world, None);
        return;
    };
    let tokens = theme::ui_tokens(ctx);
    let color = tokens.accents.log_info;
    let stroke_kind = match target {
        GuideTarget::Panel(_) => egui::StrokeKind::Inside,
        GuideTarget::Action(_) => egui::StrokeKind::Outside,
    };
    ctx.layer_painter(layer).rect_stroke(
        rect,
        egui::CornerRadius::same(theme::CONTROL_RADIUS),
        egui::Stroke::new(HIGHLIGHT_STROKE_WIDTH, color),
        stroke_kind,
    );
    set_highlight_rect(world, Some(rect));
}

fn draw_progress_strip(ui: &mut egui::Ui, states: &[StepState], tokens: &theme::ThemeTokens) {
    let count = states.len().max(1);
    let spacing = ui.spacing().item_spacing.x * 0.5;
    let height = 6.0;
    let total_width = ui.available_width().max(120.0);
    let (strip_rect, _) = ui.allocate_exact_size(egui::vec2(total_width, height), egui::Sense::hover());
    let cell_width = ((total_width - spacing * (count.saturating_sub(1) as f32)) / count as f32).max(4.0);
    let painter = ui.painter();
    for (index, state) in states.iter().enumerate() {
        let x = strip_rect.min.x + index as f32 * (cell_width + spacing);
        let pill = egui::Rect::from_min_size(egui::pos2(x, strip_rect.min.y), egui::vec2(cell_width, height));
        let (fill, stroke) = match state {
            StepState::Done => (tokens.accents.ok, egui::Stroke::NONE),
            StepState::Current => (tokens.accents.log_info, egui::Stroke::NONE),
            StepState::Skipped => (tokens.accents.unsaved, egui::Stroke::NONE),
            StepState::Pending => (tokens.well, egui::Stroke::new(1.0, tokens.line)),
        };
        painter.rect(
            pill,
            egui::CornerRadius::same(2),
            fill,
            stroke,
            egui::StrokeKind::Inside,
        );
    }
}

/// Draws the guided walk-through step panel, handles its keyboard shortcuts (`Alt+N` next,
/// `Alt+B` back, `Escape` skip or close while not playing), and paints the highlight outline over
/// the target control or panel. Call once per editor frame after the menus, toolbar and dock have
/// laid out.
#[tracing::instrument(target = "regia_editor", skip_all, name = "first_hour_guide_show")]
pub fn show(ctx: &egui::Context, world: &mut World) {
    let visible = world
        .get_resource::<FirstHourGuide>()
        .is_some_and(FirstHourGuide::panel_visible);
    if !visible {
        set_highlight_rect(world, None);
        return;
    }

    let playing = world
        .get_resource::<PieStatus>()
        .is_some_and(|status| status.mode.is_some());
    let keys_allowed = !playing && !ctx.text_edit_focused() && !crate::drawers::drawer_open(world);
    if keys_allowed {
        let active = world
            .get_resource::<FirstHourGuide>()
            .is_some_and(FirstHourGuide::active);
        if active {
            let next_key = ctx.input_mut(|i| {
                i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::ALT, egui::Key::N))
            });
            let back_key = ctx.input_mut(|i| {
                i.consume_shortcut(&egui::KeyboardShortcut::new(egui::Modifiers::ALT, egui::Key::B))
            });
            let esc_key = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if next_key && claim_frame_action(ctx) {
                let _ = next(world);
            } else if back_key && claim_frame_action(ctx) {
                let _ = back(world);
            } else if esc_key && claim_frame_action(ctx) {
                let _ = skip(world);
            }
        } else if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            && claim_frame_action(ctx)
        {
            dismiss(world);
        }
    }

    let Some(snapshot) = world.get_resource::<FirstHourGuide>().cloned() else {
        return;
    };
    if !snapshot.panel_visible() {
        set_highlight_rect(world, None);
        return;
    }

    if let Some(target) = snapshot.highlight() {
        paint_highlight(ctx, world, target);
    } else {
        set_highlight_rect(world, None);
    }

    enum PanelAction {
        Next,
        Back,
        Skip,
        Close,
    }
    let mut clicked = None;
    let tokens = theme::ui_tokens(ctx);
    let screen = ctx.content_rect();
    let default_width = 340.0_f32.min((screen.width() - 24.0).max(200.0));
    let default_pos = egui::pos2(
        (screen.right() - default_width - 16.0).max(screen.left() + 8.0),
        (screen.bottom() - 240.0).max(screen.top() + 56.0),
    );

    egui::Window::new(tr!("ed-first-hour-guide-window-title", "Guided walk-through"))
        .id(egui::Id::new("first-hour-guide-window"))
        .order(egui::Order::Foreground)
        .collapsible(false)
        .resizable(false)
        .default_width(default_width)
        .max_width(default_width)
        .default_pos(default_pos)
        .show(ctx, |ui| {
            draw_progress_strip(ui, snapshot.states(), &tokens);
            ui.add_space(4.0);
            if let (Some(index), Some(step)) = (snapshot.current_index(), snapshot.current_step()) {
                ui.weak(tr!(
                    "ed-first-hour-guide-step-counter",
                    "Step { $current } of { $total }",
                    current = index + 1,
                    total = STEPS.len()
                ));
                ui.strong(step.title.text());
                ui.label(step.body.text());
                let target_name = target_display_name(step.target);
                ui.weak(tr!(
                    "ed-first-hour-guide-highlighted-target",
                    "Look for: { $target }",
                    target = target_name
                ));
                ui.separator();
                ui.horizontal(|ui| {
                    let back_btn = parity::action_enabled(ui, index > 0, &parity::FIRST_HOUR_BACK, None);
                    if crate::a11y_audit::name(
                        back_btn,
                        egui::WidgetType::Button,
                        &tr!(
                            "ed-first-hour-guide-back-a11y",
                            "Back: previous walk-through step (Alt+B)"
                        ),
                    )
                    .clicked()
                    {
                        clicked = Some(PanelAction::Back);
                    }
                    let next_btn = parity::action_button(ui, &parity::FIRST_HOUR_NEXT);
                    if crate::a11y_audit::name(
                        next_btn,
                        egui::WidgetType::Button,
                        &tr!(
                            "ed-first-hour-guide-next-a11y",
                            "Next: next walk-through step (Alt+N)"
                        ),
                    )
                    .clicked()
                    {
                        clicked = Some(PanelAction::Next);
                    }
                    let skip_btn = parity::action_button(ui, &parity::FIRST_HOUR_SKIP);
                    if crate::a11y_audit::name(
                        skip_btn,
                        egui::WidgetType::Button,
                        &tr!("ed-first-hour-guide-skip-a11y", "Skip: end walk-through (Esc)"),
                    )
                    .clicked()
                    {
                        clicked = Some(PanelAction::Skip);
                    }
                });
            } else if let Some(ended) = snapshot.ended() {
                let heading = match ended {
                    GuideEnd::Finished => tr!("ed-first-hour-guide-finished-title", "Walk-through finished"),
                    GuideEnd::Skipped => tr!("ed-first-hour-guide-skipped-title", "Walk-through skipped"),
                };
                ui.strong(heading);
                let done = snapshot
                    .states()
                    .iter()
                    .filter(|state| **state == StepState::Done)
                    .count();
                ui.label(tr!(
                    "ed-first-hour-guide-ended-summary",
                    "{ $done } of { $total } steps completed.",
                    done = done,
                    total = STEPS.len()
                ));
                ui.separator();
                let close_btn = parity::action_button(ui, &parity::FIRST_HOUR_CLOSE);
                if crate::a11y_audit::name(
                    close_btn,
                    egui::WidgetType::Button,
                    &tr!("ed-first-hour-guide-close-a11y", "Close walk-through (Esc)"),
                )
                .clicked()
                {
                    clicked = Some(PanelAction::Close);
                }
            }
        });

    if let Some(action) = clicked
        && claim_frame_action(ctx)
    {
        match action {
            PanelAction::Next => {
                let _ = next(world);
            }
            PanelAction::Back => {
                let _ = back(world);
            }
            PanelAction::Skip => {
                let _ = skip(world);
            }
            PanelAction::Close => dismiss(world),
        }
    }
}

/// Re-runs the current step's check when the editor state it reads changed, and advances past
/// every step whose check passes. Call once per editor frame; idempotent within a frame.
#[tracing::instrument(target = "regia_editor", skip_all, name = "first_hour_guide_tick")]
pub fn tick(world: &mut World) {
    if !world
        .get_resource::<FirstHourGuide>()
        .is_some_and(FirstHourGuide::active)
    {
        return;
    }
    let now = signature(world);
    if world
        .get_resource::<FirstHourGuide>()
        .is_some_and(|guide| guide.signature == Some(now))
    {
        return;
    }
    let mut guide = take(world);
    // Bounded: each pass either stops or advances one step.
    for _ in 0..STEPS.len() {
        if !guide.active {
            break;
        }
        let index = guide.current;
        guide.checks_run += 1;
        if !passes(world, STEPS[index].check, &guide.baseline) {
            break;
        }
        guide.states[index] = StepState::Done;
        guide = enter(world, guide, index + 1);
    }
    if guide.active {
        guide.signature = Some(signature(world));
    }
    world.insert_resource(guide);
}

fn step_json(index: usize, step: &GuideStep, state: Option<StepState>) -> Value {
    let mut row = json!({
        "index": index,
        "id": step.id,
        "title": step.title.text(),
        "body": step.body.text(),
        "target": { "kind": step.target.kind(), "id": step.target.id() },
    });
    if let (Some(state), Value::Object(map)) = (state, &mut row) {
        map.insert("state".into(), Value::from(state.as_str()));
    }
    row
}

/// The walk-through's state as the agent method reports it.
#[must_use]
pub fn status_json(world: &World) -> Value {
    let fallback = FirstHourGuide::default();
    let guide = world.get_resource::<FirstHourGuide>().unwrap_or(&fallback);
    let current = guide.current_step();
    let count_of = |wanted: StepState| guide.states.iter().filter(|s| **s == wanted).count();
    json!({
        "active": guide.active,
        "step": guide.current_index(),
        "step_id": current.map(|step| step.id),
        "highlight": current.map(|step| json!({ "kind": step.target.kind(), "id": step.target.id() })),
        "source": guide.source.map(GuideSource::as_str),
        "ended": guide.ended.map(GuideEnd::as_str),
        "done": count_of(StepState::Done),
        "skipped": count_of(StepState::Skipped),
        "total": STEPS.len(),
        "steps": STEPS
            .iter()
            .enumerate()
            .map(|(index, step)| step_json(index, step, Some(guide.states[index])))
            .collect::<Vec<_>>(),
    })
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn text_param<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(RpcError::wrong_type(key, "a string")),
    }
}

/// `editor.first_hour { action, from? }`.
fn editor_first_hour(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = text_param(params, "action")?.ok_or_else(|| {
        RpcError::invalid_params("`action` (steps, status, start, next, back or skip) is required")
    })?;
    match action {
        "steps" => {
            return Ok(json!({
                "steps": STEPS
                    .iter()
                    .enumerate()
                    .map(|(index, step)| step_json(index, step, None))
                    .collect::<Vec<_>>(),
            }));
        }
        "status" => {}
        "start" => {
            let source = match text_param(params, "from")? {
                None => GuideSource::Agent,
                Some(name) => GuideSource::parse(name).ok_or_else(|| {
                    RpcError::invalid_params(format!("`from` is help_menu, samples or agent, not `{name}`"))
                })?,
            };
            start(world, source);
        }
        "next" => next(world).map_err(GuideError::rpc)?,
        "back" => back(world).map_err(GuideError::rpc)?,
        "skip" => skip(world).map_err(GuideError::rpc)?,
        other => {
            return Err(RpcError::invalid_params(format!(
                "`action` is steps, status, start, next, back or skip, not `{other}`"
            )));
        }
    }
    tick(world);
    Ok(status_json(world))
}

/// The guided walk-through agent method.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.first_hour",
            tool: "first_hour",
            description: "The guided first-hour walk-through that builds a small level: steps lists the steps, status reports progress, start begins on the first step, next moves on (a step not yet done is marked skipped), back returns one step, skip ends the walk-through. A step is done when its check passes on the open level (a new level, shapes added, a shape moved, a light, a player start, the level saved, play running), and the guide then moves on by itself. Progress is view state and never on the undo stack.",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: true,
                    description: "`steps`, `status`, `start`, `next`, `back` or `skip`.",
                },
                ParamSchema {
                    name: "from",
                    kind: "string",
                    required: false,
                    description: "start: `help_menu`, `samples` or `agent` (default), reported back as source.",
                },
            ],
            result: "steps: { steps: [{ index, id, title, body, target: { kind, id } }] }; otherwise { active, step, step_id, highlight: { kind, id } | null, source, ended: finished|skipped|null, done, skipped, total, steps: [{ index, id, title, body, target, state: pending|current|done|skipped }] }",
            mutating: true,
            permission: Permission::EditScene,
        },
        editor_first_hour as Handler,
    )]
}
