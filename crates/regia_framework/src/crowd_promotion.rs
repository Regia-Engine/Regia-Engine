// SPDX-License-Identifier: MPL-2.0
//! Crowd promotion (ADR-10992, `book/agents/crowd-promotion.md`): a cheap crowd agent of
//! [`CrowdAnimation`] becomes a full character when a player comes near (or gameplay asks), and goes
//! back into the crowd when the players leave.
//!
//! - An agent within [`CrowdPromotion::radius_m`] of a [`CrowdPromotionPlayer`] is promoted, nearest
//!   first (ties by agent id), up to [`CrowdPromotion::max_promoted`]. Gameplay promotes with
//!   [`promote_agent`] (at once) or [`CrowdPromotionState::request`] (at the next fixed step); both
//!   respect the cap.
//! - A promoted character farther than [`CrowdPromotion::demote_radius_m`] from every player for
//!   [`CrowdPromotion::demote_after_s`] seconds is demoted.
//! - **Hand-off.** The character takes the agent's position (bit for bit), velocity (bit for bit)
//!   and heading ([`CrowdHandoff`]), its pose ([`CrowdPoseHandoff`]: the rig's `JointGlobals` and
//!   `SkinPalette` are the crowd's on the promoted frame, and an `Animator` fades from the crowd's
//!   pose over [`CrowdPromotion::blend_s`]) and, through [`CrowdGaitTable`], graph parameters for
//!   the agent's gait. Components on the agent's entity (health, a game's own state) stay where they
//!   are. The crowd agent is suspended and its `CrowdMember` rigs hidden the same step.
//!   Demotion hands back position, velocity and yaw; the crowd picks the gait from the speed and
//!   goes on from the phase it had.
//! - **Character body.** When [`CrowdPromotionHooks::on_promote`] adds [`CharacterMovement`], the
//!   character's capsule components move to a body entity ([`CrowdCharacterBody`] on the link,
//!   [`CrowdBodyOf`] on the body) whose `Transform` is the capsule centre, `CrowdHandoff::pivot`
//!   above the feet. The link's `Transform` stays at the feet and follows the body each fixed
//!   step, so the replicated record and a feet-origin mesh on the link never jump by the capsule
//!   height. [`CrowdPromotionHooks::on_placed`] runs after that split with the final hand-off.
//! - **Entities.** An agent is promoted on its [`CrowdAgentLink`] entity, or on a new one. On a
//!   server the link entity is the agent's replicated record: [`publish_crowd_links`] writes its
//!   `Transform` on the steps the agent's LOD interval updates it, so the network sends a far
//!   agent's state at its own cadence. Promoting on the same entity keeps its `NetId`, so a client
//!   sees no despawn and no spawn: the proxy goes on interpolating from where it was.
//! - **Network** (feature `net`): the server owns promotion (the fixed-step systems do nothing on a
//!   client). [`CrowdPromoted`] and [`CrowdHandoff`] are replicated components, opt-in on both sides
//!   with [`CrowdPromotionPlugin`]'s `net` registration; the client hides its own crowd instance of
//!   the agent when [`CrowdPromoted`] arrives and feeds every other agent's interpolated link
//!   position into its crowd each frame, so an agent on a long update interval moves every frame.
//! - **Debug view.** [`CrowdDebugView`] (`render.set_debug_view { mode: "crowd_lod" }`) draws each
//!   agent colored by LOD tier ([`tier_color`]), promoted characters in [`PROMOTED_COLOR`], and the
//!   promotion and demotion radii around each player ([`crowd_debug_rows`] is the same data).
//!
//! Crowd levels of detail follow Pettré et al., "Real-time navigating crowds: scalable simulation
//! and rendering", CAVW 17(3-4), 2006; the promotion rule and the hand-off mapping are original
//! (`docs/provenance.md`).

use std::collections::{BTreeMap, BTreeSet};

use regia_animation::components::{Animator, JointGlobals, SkinPalette};
use regia_animation::foot_ik::FootPlacement;
use regia_animation::pose::Pose;
use regia_animation::{CrowdAgentId, CrowdAnimation, CrowdMember};
use regia_app::prelude::*;
use regia_core::math::{Color, Mat4, Quat, Vec3, det_yaw_of, det_yaw_quat};
use regia_scene::Transform;
use regia_scene::components::Visibility;

use crate::character::{CharacterMovement, CharacterState, MovementMode};

/// Error code: a promotion found the cap ([`CrowdPromotion::max_promoted`]) reached.
pub const CODE_CAP_REACHED: &str = "crowd_cap_reached";
/// Error code: no such crowd agent.
pub const CODE_NOT_AGENT: &str = "crowd_not_agent";
/// Error code: the agent is promoted already.
pub const CODE_ALREADY_PROMOTED: &str = "crowd_already_promoted";
/// Error code: the entity is not a promoted crowd character.
pub const CODE_NOT_PROMOTED: &str = "crowd_not_promoted";
/// Error code: no [`CrowdAnimation`] or [`CrowdPromotion`] resource in this app.
pub const CODE_NOT_RUNNING: &str = "crowd_not_running";
/// Error code: a client asked; the server owns promotion.
pub const CODE_CLIENT_SIDE: &str = "crowd_client_side";

/// The promotion color of the debug view.
pub const PROMOTED_COLOR: Color = Color::rgb(1.0, 0.2, 0.75);
/// The promotion radius color of the debug view.
pub const RADIUS_COLOR: Color = Color::rgb(1.0, 0.85, 0.1);
/// The demotion radius color of the debug view.
pub const DEMOTE_RADIUS_COLOR: Color = Color::rgb(0.55, 0.45, 0.1);

/// Promotion settings. Insert it (with [`CrowdPromotionPlugin`]) to turn promotion on.
#[derive(Resource, Clone, Debug, PartialEq)]
pub struct CrowdPromotion {
    /// An agent this close to a player (meters, horizontal and vertical) is promoted.
    pub radius_m: f32,
    /// A promoted character farther than this from every player starts its demotion timer.
    pub demote_radius_m: f32,
    /// Seconds beyond [`CrowdPromotion::demote_radius_m`] before a demotion (`T`).
    pub demote_after_s: f32,
    /// Most promoted characters at once.
    pub max_promoted: usize,
    /// Seconds an `Animator` on the promoted entity fades from the crowd's pose to its own.
    pub blend_s: f32,
    /// The prefab the game's [`CrowdPromotionHooks::on_promote`] instantiates for a promoted
    /// character (a path; the hook decides how to spawn it). Reported by `crowd.promotion_status`.
    pub archetype_prefab: Option<String>,
}

impl Default for CrowdPromotion {
    fn default() -> Self {
        Self {
            radius_m: 12.0,
            demote_radius_m: 18.0,
            demote_after_s: 3.0,
            max_promoted: 16,
            blend_s: 0.25,
            archetype_prefab: None,
        }
    }
}

/// What turns a promoted entity into the game's full character and back (on a server or offline,
/// and on a client when [`CrowdPromoted`] arrives or is removed). Plain function pointers, so the
/// resource stays `Clone`.
#[derive(Resource, Clone, Copy, Debug, Default)]
pub struct CrowdPromotionHooks {
    /// Runs on the link entity after the hand-off components and initial rig pose
    /// (`JointGlobals`, `SkinPalette`) are on it: add the character's components (or instantiate
    /// [`CrowdPromotion::archetype_prefab`]). `CrowdHandoff::pivot` is still zero here (the
    /// argument and the stored component, on every side), because the capsule is not placed yet.
    /// A [`CharacterMovement`] added here moves to a body entity at the capsule centre
    /// ([`CrowdCharacterBody`]) together with `Character`, `CharacterInput`, `CharacterState`,
    /// `CharacterAnchored`, `CharacterSteppedExternally`, `RootMotionDriven` (a `rig: None` becomes
    /// the link, which keeps the `Animator`), `SampledRootMotion`, `regia_physics::CharacterBody`,
    /// `CharacterTraversal` and `TraversalSettings`; the link stays at the feet. A `Ragdoll` stays
    /// on the link (a limp or active one holds the body's capsule), and a `FootPlacement` on the
    /// link resolves the body's `CharacterState`. A `CharacterState` gets the hand-off velocity
    /// and grounded walking state, and an `Animator` on the link gets the [`CrowdGaitTable`]
    /// parameters. On a client the body is also marked `CharacterSteppedExternally`: the server
    /// steps the capsule, and the client body follows the interpolated link plus the pivot.
    pub on_promote: Option<fn(&mut World, Entity, &CrowdHandoff)>,
    /// Runs on the link entity after `on_promote` and the placement: `CrowdHandoff::pivot` (the
    /// argument and the stored component) is the final offset from the feet to the capsule centre,
    /// and [`CrowdCharacterBody`] names the body when there is one. Mount a feet-origin mesh on the
    /// link at the origin (the link's `Transform` is the feet), or on the body at `-pivot`. On a
    /// client the pivot is the client body's (the replicated pivot, or `radius + half_height`
    /// before the server's arrives), or the replicated pivot without a body.
    pub on_placed: Option<fn(&mut World, Entity, &CrowdHandoff)>,
    /// Runs on the link entity before the crowd takes the agent back: remove the character's
    /// components. On a server or offline the crowd resumes at the link's `Transform` when this
    /// hook moved it; otherwise at the body's capsule centre minus `CrowdHandoff::pivot` (or the
    /// link's `Transform` without a body). The engine despawns the body after this hook.
    pub on_demote: Option<fn(&mut World, Entity)>,
}

/// On a promoted link entity: the body entity that carries the character's capsule (when
/// `on_promote` added [`CharacterMovement`]). On a server or offline the body is stepped and the
/// link follows it; on a client the body is not stepped and follows the link. Moving the link
/// (a ragdoll recovery, a teleport) carries the body. Not replicated.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrowdCharacterBody {
    /// The body entity. Its `Transform` is the capsule centre: the link's `Transform` plus
    /// `CrowdHandoff::pivot`.
    pub body: Entity,
}

/// On a promoted character's body entity: the link it belongs to. Not replicated.
#[derive(Component, Clone, Copy, Debug, PartialEq, Eq)]
pub struct CrowdBodyOf {
    /// The link entity (the agent's replicated record).
    pub link: Entity,
    /// The crowd agent.
    pub agent: u32,
}

/// One gait's graph target in [`CrowdGaitTable`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CrowdGaitTarget {
    /// The state the character's graph should be in for this gait (reported in the hand-off).
    pub state: String,
    /// Float parameters to set on the character's `Animator` (for example `("Speed", 1.3)`).
    pub params: Vec<(String, f32)>,
}

/// The per-archetype hand-off table: `archetypes[a][g]` is the graph target of archetype `a`'s
/// gait `g` (the crowd's gait order). An archetype or gait without an entry sets no parameter.
#[derive(Resource, Clone, Debug, Default, PartialEq)]
pub struct CrowdGaitTable {
    /// Targets per archetype, per gait.
    pub archetypes: Vec<Vec<CrowdGaitTarget>>,
}

impl CrowdGaitTable {
    /// The target of archetype `archetype`'s gait `gait`, if any.
    #[must_use]
    pub fn target(&self, archetype: usize, gait: usize) -> Option<&CrowdGaitTarget> {
        self.archetypes.get(archetype)?.get(gait)
    }
}

/// Marks a player: agents near its `Transform` are promoted. On a server, mark each player's pawn.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrowdPromotionPlayer;

/// The entity standing for a crowd agent: on a server its replicated record, on a client its copy.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "net", derive(regia_net::Replicate))]
pub struct CrowdAgentLink {
    /// The crowd agent ([`CrowdAgentId`]); the server's and the client's crowds are built in the
    /// same order, so the id names the same agent on both.
    pub agent: u32,
}

/// Why an agent was promoted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PromotionReason {
    /// A player came within the promotion radius.
    #[default]
    Proximity,
    /// Gameplay asked ([`CrowdPromotionState::request`], [`promote_agent`]): damaged, talked to.
    Gameplay,
    /// The agent protocol asked (`crowd.promote`).
    Agent,
}

impl PromotionReason {
    /// The reason's name in the agent protocol.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proximity => "proximity",
            Self::Gameplay => "gameplay",
            Self::Agent => "agent",
        }
    }

    /// The wire code of the reason.
    #[must_use]
    pub fn code(self) -> u8 {
        match self {
            Self::Proximity => 0,
            Self::Gameplay => 1,
            Self::Agent => 2,
        }
    }

    /// The reason of a wire code (unknown codes read as [`PromotionReason::Gameplay`]).
    #[must_use]
    pub fn from_code(code: u8) -> Self {
        match code {
            0 => Self::Proximity,
            2 => Self::Agent,
            _ => Self::Gameplay,
        }
    }
}

/// On a promoted character's entity: which agent it stands for. Replicated (feature `net`): a
/// client hides its own crowd instance of the agent while it is present.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "net", derive(regia_net::Replicate))]
pub struct CrowdPromoted {
    /// The crowd agent.
    pub agent: u32,
    /// [`PromotionReason::code`].
    pub reason: u8,
    /// The server's promotion step count when it was promoted.
    pub at_step: u32,
}

/// The state a promotion hands to the character: the transition record. Replicated (feature
/// `net`) with [`CrowdPromoted`], so a client starts the character where the agent was.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "net", derive(regia_net::Replicate))]
pub struct CrowdHandoff {
    /// The crowd agent.
    pub agent: u32,
    /// World position.
    pub position: Vec3,
    /// World velocity, m/s.
    pub velocity: Vec3,
    /// Heading: yaw about +Y, radians (the character's rotation is `det_yaw_quat(yaw)`).
    pub yaw: f32,
    /// The archetype index.
    pub archetype: u16,
    /// Lower gait of the crowd's blended pair.
    pub gait: u16,
    /// Blend weight toward `gait + 1`.
    pub weight: f32,
    /// Normalised gait phase.
    pub phase: f32,
    /// The agent's LOD tier at the promotion.
    pub tier: u8,
    /// Offset from the crowd rig origin (the feet, the link's `Transform`) to the character body's
    /// capsule centre: `Vec3::new(0.0, radius + half_height, 0.0)` when `on_promote` added
    /// [`CharacterMovement`], or `Vec3::ZERO` without a body. Zero while `on_promote` runs; final
    /// in `on_placed`.
    pub pivot: Vec3,
}

/// The crowd pose a promoted rig starts from (not replicated: each process takes it from its own
/// crowd). An `Animator` on the entity fades from it over `blend_s`.
#[derive(Component, Clone, Debug, Default)]
pub struct CrowdPoseHandoff {
    /// The agent's local pose.
    pub pose: Pose,
    /// The agent's object-space joint matrices.
    pub globals: Vec<Mat4>,
    /// Fade length, seconds.
    pub blend_s: f32,
    /// Seconds faded so far.
    pub elapsed_s: f32,
}

impl CrowdPoseHandoff {
    /// The crowd pose's weight at `elapsed_s`: 1 on the promoted frame, then a smoothstep to 0.
    #[must_use]
    pub fn weight(&self) -> f32 {
        if self.blend_s.is_nan() || self.blend_s <= 0.0 {
            return if self.elapsed_s > 0.0 { 0.0 } else { 1.0 };
        }
        let t = (self.elapsed_s / self.blend_s).clamp(0.0, 1.0);
        1.0 - t * t * (3.0 - 2.0 * t)
    }
}

/// A `CrowdMember` rig hidden by a promotion, with the visibility it had.
#[derive(Component, Clone, Copy, Debug)]
pub struct CrowdHiddenByPromotion(pub Visibility);

/// Previous `JointGlobals` and `SkinPalette` on a link entity before promotion replaced them, so
/// demotion restores them or removes the ones promotion inserted.
#[derive(Component, Clone, Debug)]
struct SavedRigPose {
    globals: Option<JointGlobals>,
    palette: Option<SkinPalette>,
    inserted_globals: bool,
    inserted_palette: bool,
}

fn seed_rig_pose(world: &mut World, entity: Entity, globals: Option<Vec<Mat4>>, palette: Option<Vec<Mat4>>) {
    let Ok(mut e) = world.get_entity_mut(entity) else {
        return;
    };
    let had_backup = e.contains::<SavedRigPose>();
    let prev_globals = if !had_backup && globals.is_some() {
        e.get::<JointGlobals>().cloned()
    } else {
        None
    };
    let prev_palette = if !had_backup && palette.is_some() {
        e.get::<SkinPalette>().cloned()
    } else {
        None
    };
    let inserted_globals = globals.is_some();
    let inserted_palette = palette.is_some();
    if let Some(globals) = globals {
        e.insert(JointGlobals { globals });
    }
    if let Some(matrices) = palette {
        e.insert(SkinPalette { matrices });
    }
    if !had_backup && (inserted_globals || inserted_palette) {
        e.insert(SavedRigPose {
            globals: prev_globals,
            palette: prev_palette,
            inserted_globals,
            inserted_palette,
        });
    }
}

fn restore_rig_pose(world: &mut World, entity: Entity) {
    let Ok(mut e) = world.get_entity_mut(entity) else {
        return;
    };
    let Some(saved) = e.take::<SavedRigPose>() else {
        return;
    };
    match saved.globals {
        Some(old) => {
            e.insert(old);
        }
        None if saved.inserted_globals => {
            e.remove::<JointGlobals>();
        }
        None => {}
    }
    match saved.palette {
        Some(old) => {
            e.insert(old);
        }
        None if saved.inserted_palette => {
            e.remove::<SkinPalette>();
        }
        None => {}
    }
}

/// The crowd-LOD debug view (`render.set_debug_view { mode: "crowd_lod" }`).
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrowdDebugView {
    /// Draw it.
    pub enabled: bool,
}

/// Counters since the plugin started.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrowdPromotionCounters {
    /// Promotions.
    pub promotions: u64,
    /// Demotions.
    pub demotions: u64,
    /// Promotions refused because the cap was reached.
    pub cap_refusals: u64,
}

#[derive(Clone, Copy, Debug)]
struct Promoted {
    entity: Entity,
    body: Option<Entity>,
    reason: PromotionReason,
    at_step: u64,
    outside_s: f32,
    last_position: Vec3,
    velocity: Vec3,
    pivot: Vec3,
    /// The link's translation and rotation as the last body sync left them. A link found
    /// elsewhere was moved by another system (a ragdoll get-up snap, a teleport), and the body
    /// follows it.
    synced: (Vec3, Quat),
}

/// Promotion bookkeeping (inserted by [`CrowdPromotionPlugin`]).
#[derive(Resource, Debug, Default)]
pub struct CrowdPromotionState {
    promoted: BTreeMap<u32, Promoted>,
    /// Agents explicitly demoted (`demote_entity` / `request_demotion`) while inside `radius_m`:
    /// skipped by the proximity pass until they leave `radius_m` or are explicitly promoted.
    demote_hold: BTreeSet<u32>,
    requests: Vec<(u32, PromotionReason)>,
    demote_requests: Vec<Entity>,
    step: u64,
    /// Counters.
    pub counters: CrowdPromotionCounters,
}

impl CrowdPromotionState {
    /// Ask to promote `agent` at the next fixed step (gameplay: damaged, talked to). It bypasses
    /// the radius, not the cap.
    pub fn request(&mut self, agent: u32, reason: PromotionReason) {
        self.requests.push((agent, reason));
    }

    /// Ask to demote a promoted character at the next fixed step.
    pub fn request_demotion(&mut self, entity: Entity) {
        self.demote_requests.push(entity);
    }

    /// Promoted agents, in agent order.
    pub fn promoted_agents(&self) -> impl Iterator<Item = u32> + '_ {
        self.promoted.keys().copied()
    }

    /// The entity of a promoted agent (its link).
    #[must_use]
    pub fn entity_of(&self, agent: u32) -> Option<Entity> {
        self.promoted.get(&agent).map(|p| p.entity)
    }

    /// The character body of a promoted agent ([`CrowdCharacterBody`]), when it has one.
    #[must_use]
    pub fn body_of(&self, agent: u32) -> Option<Entity> {
        self.promoted.get(&agent).and_then(|p| p.body)
    }

    /// The promoted agent whose link or body is `entity`.
    fn agent_of(&self, entity: Entity) -> Option<u32> {
        self.promoted
            .iter()
            .find(|(_, p)| p.entity == entity || p.body == Some(entity))
            .map(|(a, _)| *a)
    }

    /// Promotion steps run.
    #[must_use]
    pub fn step(&self) -> u64 {
        self.step
    }
}

/// Why a promotion or demotion failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CrowdPromotionError {
    /// No [`CrowdAnimation`] or [`CrowdPromotion`] resource.
    NotRunning,
    /// Called on a network client.
    ClientSide,
    /// No such agent.
    NotAgent(u32),
    /// The agent is promoted already.
    AlreadyPromoted(u32),
    /// The cap is reached.
    CapReached(usize),
    /// The entity is not a promoted crowd character.
    NotPromoted(Entity),
}

impl CrowdPromotionError {
    /// The agent-protocol error code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotRunning => CODE_NOT_RUNNING,
            Self::ClientSide => CODE_CLIENT_SIDE,
            Self::NotAgent(_) => CODE_NOT_AGENT,
            Self::AlreadyPromoted(_) => CODE_ALREADY_PROMOTED,
            Self::CapReached(_) => CODE_CAP_REACHED,
            Self::NotPromoted(_) => CODE_NOT_PROMOTED,
        }
    }
}

impl std::fmt::Display for CrowdPromotionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRunning => write!(
                f,
                "[{}] no CrowdAnimation or CrowdPromotion resource",
                self.code()
            ),
            Self::ClientSide => write!(f, "[{}] the server owns crowd promotion", self.code()),
            Self::NotAgent(a) => write!(f, "[{}] no crowd agent {a}", self.code()),
            Self::AlreadyPromoted(a) => write!(f, "[{}] crowd agent {a} is promoted already", self.code()),
            Self::CapReached(cap) => write!(f, "[{}] {cap} characters promoted (max_promoted)", self.code()),
            Self::NotPromoted(e) => write!(
                f,
                "[{}] entity {e:?} is not a promoted crowd character",
                self.code()
            ),
        }
    }
}

impl std::error::Error for CrowdPromotionError {}

/// Adds crowd promotion: [`CrowdPromotionState`], the fixed-step promotion and link systems (only
/// on a server or offline), the pose fade, and with feature `net` the replicated components and
/// the client's follow system. Add it after `CrowdAnimationPlugin` (and `NetPlugin`). Insert
/// [`CrowdPromotion`] to configure it (the default is inserted when missing).
#[derive(Default)]
pub struct CrowdPromotionPlugin;

impl Plugin for CrowdPromotionPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<CrowdPromotion>()
            .init_resource::<CrowdPromotionState>()
            .init_resource::<CrowdPromotionHooks>()
            .init_resource::<CrowdGaitTable>()
            .init_resource::<CrowdDebugView>();
        #[cfg(feature = "net")]
        {
            net::register(app);
            app.add_systems(
                FixedUpdate,
                (crowd_promotion_step, publish_crowd_links)
                    .chain()
                    .after(regia_animation::crowd::step_crowd_animation)
                    .in_set(regia_net::NetSet::Gameplay),
            );
            app.add_systems(
                PostUpdate,
                net::follow_crowd_links.after(regia_net::NetSet::Interpolate),
            );
        }
        #[cfg(not(feature = "net"))]
        app.add_systems(
            FixedUpdate,
            (crowd_promotion_step, publish_crowd_links)
                .chain()
                .after(regia_animation::crowd::step_crowd_animation),
        );
        app.add_systems(
            Update,
            fade_promoted_poses.after(regia_animation::systems::evaluate_animators),
        );
        #[cfg(feature = "client")]
        app.add_systems(
            PostUpdate,
            draw_crowd_debug_view.run_if(crowd_debug_view_on).run_if(
                regia_render::gizmos::gizmo_group_enabled::<regia_render::gizmos::DefaultGizmoConfigGroup>,
            ),
        );
    }
}

/// Whether this process is a network client (feature `net`; always false without it).
fn is_client(world: &World) -> bool {
    #[cfg(feature = "net")]
    {
        world
            .get_resource::<regia_net::NetMode>()
            .is_some_and(|m| m.is_client())
    }
    #[cfg(not(feature = "net"))]
    {
        let _ = world;
        false
    }
}

/// The agents to promote: those of `candidates` (agent, position) within `radius` of a player,
/// nearest first (ties by agent id), at most `room` of them. Returns (agent, distance).
#[must_use]
pub fn select_nearest(
    candidates: &[(u32, Vec3)],
    players: &[Vec3],
    radius: f32,
    room: usize,
) -> Vec<(u32, f32)> {
    if room == 0 || players.is_empty() || radius.is_nan() || radius < 0.0 {
        return Vec::new();
    }
    let mut near: Vec<(u32, f32)> = candidates
        .iter()
        .filter_map(|&(agent, at)| {
            let d = nearest_distance(at, players)?;
            (d <= radius).then_some((agent, d))
        })
        .collect();
    near.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    near.truncate(room);
    near
}

fn nearest_distance(at: Vec3, players: &[Vec3]) -> Option<f32> {
    players
        .iter()
        .map(|p| p.distance(at))
        .filter(|d| d.is_finite())
        .min_by(f32::total_cmp)
}

fn fixed_dt(world: &World) -> f32 {
    world
        .get_resource::<regia_app::FixedTime>()
        .map(|f| f.step().as_secs_f32())
        .filter(|s| s.is_finite() && *s > 0.0)
        .or_else(|| {
            world
                .get_resource::<CrowdAnimation>()
                .map(|c| c.0.settings().fixed_step)
                .filter(|s| s.is_finite() && *s > 0.0)
        })
        .unwrap_or(1.0 / 60.0)
}

fn players(world: &mut World) -> Vec<Vec3> {
    let mut q = world.query_filtered::<&Transform, With<CrowdPromotionPlayer>>();
    q.iter(world).map(|t| t.translation).collect()
}

fn links(world: &mut World) -> BTreeMap<u32, Entity> {
    let mut q = world.query::<(Entity, &CrowdAgentLink)>();
    let mut out = BTreeMap::new();
    for (e, link) in q.iter(world) {
        out.entry(link.agent).or_insert(e);
    }
    out
}

/// Hide (or show again) the `CrowdMember` rigs of `agent`.
fn hide_members(world: &mut World, agent: u32, hide: bool) {
    let rigs: Vec<(Entity, Option<Visibility>, Option<CrowdHiddenByPromotion>)> = {
        let mut q = world.query::<(
            Entity,
            &CrowdMember,
            Option<&Visibility>,
            Option<&CrowdHiddenByPromotion>,
        )>();
        q.iter(world)
            .filter(|(_, m, _, _)| m.agent.0 == agent)
            .map(|(e, _, v, h)| (e, v.copied(), h.copied()))
            .collect()
    };
    for (e, visibility, hidden) in rigs {
        match (hide, hidden) {
            (true, None) => {
                world.entity_mut(e).insert((
                    CrowdHiddenByPromotion(visibility.unwrap_or_default()),
                    Visibility::Hidden,
                ));
            }
            (false, Some(CrowdHiddenByPromotion(old))) => {
                world.entity_mut(e).remove::<CrowdHiddenByPromotion>().insert(old);
            }
            _ => {}
        }
    }
}

/// Promote `agent` now (exclusive access). Returns the character's entity.
///
/// # Errors
///
/// [`CrowdPromotionError`]: not running, a client, an unknown or promoted agent, the cap.
pub fn promote_agent(
    world: &mut World,
    agent: u32,
    reason: PromotionReason,
) -> Result<Entity, CrowdPromotionError> {
    if is_client(world) {
        return Err(CrowdPromotionError::ClientSide);
    }
    let settings = world
        .get_resource::<CrowdPromotion>()
        .cloned()
        .ok_or(CrowdPromotionError::NotRunning)?;
    let link = links(world).get(&agent).copied();
    promote_with(world, agent, reason, &settings, link)
}

fn promote_with(
    world: &mut World,
    agent: u32,
    reason: PromotionReason,
    settings: &CrowdPromotion,
    link: Option<Entity>,
) -> Result<Entity, CrowdPromotionError> {
    let _span = tracing::debug_span!("crowd.promote", agent).entered();
    world.init_resource::<CrowdPromotionState>();
    let id = CrowdAgentId(agent);
    let (mut handoff, pose, globals, palette) = {
        let crowd = &world
            .get_resource::<CrowdAnimation>()
            .ok_or(CrowdPromotionError::NotRunning)?
            .0;
        let state = crowd
            .agent_state(id)
            .ok_or(CrowdPromotionError::NotAgent(agent))?;
        if crowd.is_suspended(id) {
            return Err(CrowdPromotionError::AlreadyPromoted(agent));
        }
        let handoff = CrowdHandoff {
            agent,
            position: state.position,
            velocity: crowd.velocity(id).unwrap_or(Vec3::ZERO),
            yaw: state.yaw,
            archetype: u16::try_from(state.archetype).unwrap_or(u16::MAX),
            gait: u16::try_from(state.gait).unwrap_or(u16::MAX),
            weight: state.weight,
            phase: state.phase,
            tier: u8::try_from(state.tier).unwrap_or(u8::MAX),
            pivot: Vec3::ZERO,
        };
        (
            handoff,
            crowd.pose(id).cloned(),
            crowd.globals(id).map(<[Mat4]>::to_vec),
            crowd.palette(id).map(<[Mat4]>::to_vec),
        )
    };
    {
        let state = world.resource::<CrowdPromotionState>();
        if state.promoted.contains_key(&agent) {
            return Err(CrowdPromotionError::AlreadyPromoted(agent));
        }
        if state.promoted.len() >= settings.max_promoted {
            let cap = settings.max_promoted;
            world.resource_mut::<CrowdPromotionState>().counters.cap_refusals += 1;
            return Err(CrowdPromotionError::CapReached(cap));
        }
    }
    let step = world.resource::<CrowdPromotionState>().step;
    let entity = match link {
        Some(e) if world.get_entity(e).is_ok() => e,
        _ => world.spawn(CrowdAgentLink { agent }).id(),
    };
    let rotation = det_yaw_quat(handoff.yaw);
    {
        let mut e = world.entity_mut(entity);
        match e.get_mut::<Transform>() {
            Some(mut t) => {
                t.translation = handoff.position;
                t.rotation = rotation;
            }
            None => {
                e.insert(Transform {
                    translation: handoff.position,
                    rotation,
                    ..Transform::default()
                });
            }
        }
        e.insert((
            CrowdPromoted {
                agent,
                reason: reason.code(),
                at_step: u32::try_from(step).unwrap_or(u32::MAX),
            },
            handoff,
        ));
        if let (Some(pose), Some(globals)) = (pose, globals.clone()) {
            e.insert(CrowdPoseHandoff {
                pose,
                globals,
                blend_s: settings.blend_s,
                elapsed_s: 0.0,
            });
        }
    }
    seed_rig_pose(world, entity, globals, palette);
    if let Some(mut crowd) = world.get_resource_mut::<CrowdAnimation>() {
        crowd.0.set_suspended(CrowdAgentId(agent), true);
    }
    hide_members(world, agent, true);
    let hooks = world
        .get_resource::<CrowdPromotionHooks>()
        .copied()
        .unwrap_or_default();
    if let Some(hook) = hooks.on_promote {
        hook(world, entity, &handoff);
    }
    let (body, pivot) = split_character_body(world, entity, agent, &handoff);
    handoff.pivot = pivot;
    if let Some(mut stored) = world.get_mut::<CrowdHandoff>(entity) {
        stored.pivot = pivot;
    }
    apply_handoff_to_character(world, body.unwrap_or(entity), entity, &handoff);
    let synced = world
        .get::<Transform>(entity)
        .map_or((handoff.position, Quat::IDENTITY), |t| {
            (t.translation, t.rotation)
        });
    if let Some(hook) = hooks.on_placed {
        hook(world, entity, &handoff);
    }
    let mut state = world.resource_mut::<CrowdPromotionState>();
    state.demote_hold.remove(&agent);
    state.promoted.insert(
        agent,
        Promoted {
            entity,
            body,
            reason,
            at_step: step,
            outside_s: 0.0,
            last_position: handoff.position,
            velocity: handoff.velocity,
            pivot,
            synced,
        },
    );
    state.counters.promotions += 1;
    Ok(entity)
}

/// Whether the crowd agent's motion is on-ground locomotion (flat or within the walkable slope),
/// rather than airborne vertical motion.
fn is_agent_grounded(handoff: &CrowdHandoff, movement: Option<&CharacterMovement>) -> bool {
    let vy = handoff.velocity.y;
    if !vy.is_finite() {
        return true;
    }
    let h_speed = Vec3::new(handoff.velocity.x, 0.0, handoff.velocity.z).length();
    let max_slope = movement.map_or(0.785_f32, |m| m.sanitized().max_slope_angle);
    let slope_vy = h_speed * max_slope.clamp(0.0, 1.4).tan();
    vy.abs() <= slope_vy + 1.0e-3
}

/// Moves `T` from `from` to `to`, when `from` has one.
fn move_component<T: Component>(world: &mut World, from: Entity, to: Entity) {
    let Some(value) = world.get_entity_mut(from).ok().and_then(|mut e| e.take::<T>()) else {
        return;
    };
    if let Ok(mut e) = world.get_entity_mut(to) {
        e.insert(value);
    }
}

/// After `on_promote`: when the link has [`CharacterMovement`], spawn the character body at the
/// capsule centre (the link's `Transform` if the hook moved it, else `radius + half_height` above
/// the feet), move the character components onto it and put the link back at the feet. The
/// link is the replicated record, so it must not carry the capsule's height: a 1.2 m step there
/// would be interpolated over on every client. Returns the body and the pivot (feet to capsule
/// centre; zero without a body).
fn split_character_body(
    world: &mut World,
    link: Entity,
    agent: u32,
    handoff: &CrowdHandoff,
) -> (Option<Entity>, Vec3) {
    let Some(movement) = world
        .get::<CharacterMovement>(link)
        .map(CharacterMovement::sanitized)
    else {
        return (None, Vec3::ZERO);
    };
    let Some(link_transform) = world.get::<Transform>(link).copied() else {
        return (None, Vec3::ZERO);
    };
    let centre = if link_transform.translation == handoff.position {
        handoff.position + Vec3::new(0.0, movement.radius + movement.half_height, 0.0)
    } else {
        link_transform.translation
    };
    let pivot = centre - handoff.position;
    let body = spawn_character_body(world, link, agent, centre, link_transform);
    if let Some(mut t) = world.get_mut::<Transform>(link) {
        t.translation = handoff.position;
    }
    (Some(body), pivot)
}

/// Spawns the character body at `centre` (rotation and scale from `link_transform`), moves the
/// character's capsule components from the link onto it and names it in the link's
/// [`CrowdCharacterBody`]. The rig components (`Animator`, `SkinnedMesh`, `Ragdoll`,
/// `FootPlacement`) stay on the link; a `FootPlacement` there that names no other character
/// names the body, so its probe skips the capsule and it reads the body's `CharacterState`.
fn spawn_character_body(
    world: &mut World,
    link: Entity,
    agent: u32,
    centre: Vec3,
    link_transform: Transform,
) -> Entity {
    let body = world
        .spawn((
            Transform {
                translation: centre,
                ..link_transform
            },
            CrowdBodyOf { link, agent },
        ))
        .id();
    move_component::<crate::character::Character>(world, link, body);
    move_component::<CharacterMovement>(world, link, body);
    move_component::<crate::character::CharacterInput>(world, link, body);
    move_component::<CharacterState>(world, link, body);
    move_component::<crate::character::CharacterAnchored>(world, link, body);
    move_component::<crate::character::CharacterSteppedExternally>(world, link, body);
    move_component::<crate::character::SampledRootMotion>(world, link, body);
    move_component::<regia_physics::CharacterBody>(world, link, body);
    move_component::<crate::character::RootMotionDriven>(world, link, body);
    // The traversal state first: the settings require it, and would otherwise default it.
    move_component::<crate::traversal::CharacterTraversal>(world, link, body);
    move_component::<crate::traversal::TraversalSettings>(world, link, body);
    if let Some(mut driven) = world.get_mut::<crate::character::RootMotionDriven>(body)
        && driven.rig.is_none()
    {
        driven.rig = Some(link);
    }
    if let Some(mut placement) = world.get_mut::<FootPlacement>(link)
        && placement.character.is_none_or(|c| c == link)
    {
        placement.character = Some(body);
    }
    world.entity_mut(link).insert(CrowdCharacterBody { body });
    body
}

/// Undoes [`spawn_character_body`] on the link's side and despawns the body: the link's
/// `FootPlacement` stops naming it and [`CrowdCharacterBody`] is removed.
fn release_character_body(world: &mut World, link: Entity, body: Entity) {
    if let Some(mut placement) = world.get_mut::<FootPlacement>(link)
        && placement.character == Some(body)
    {
        placement.character = None;
    }
    if let Ok(mut e) = world.get_entity_mut(link)
        && e.get::<CrowdCharacterBody>().is_some_and(|b| b.body == body)
    {
        e.remove::<CrowdCharacterBody>();
    }
    if world.get_entity(body).is_ok() {
        world.despawn(body);
    }
}

/// After the placement: hand off velocity and grounded/walking state onto the `character`
/// entity's `CharacterState` and `CharacterMovement`, and apply `CrowdGaitTable` parameters onto
/// the `rig` entity's `Animator`.
fn apply_handoff_to_character(world: &mut World, character: Entity, rig: Entity, handoff: &CrowdHandoff) {
    let movement_snapshot = world.get::<CharacterMovement>(character).cloned();
    let grounded = is_agent_grounded(handoff, movement_snapshot.as_ref());
    if grounded
        && let Some(mut movement) = world.get_mut::<CharacterMovement>(character)
        && movement.mode == MovementMode::Falling
    {
        movement.mode = MovementMode::Walking;
    }
    if let Some(mut state) = world.get_mut::<CharacterState>(character) {
        state.velocity = handoff.velocity;
        if grounded {
            state.grounded = true;
            state.time_in_air = 0.0;
            state.landed_this_frame = false;
            if matches!(state.mode, MovementMode::Walking | MovementMode::Falling) {
                state.mode = MovementMode::Walking;
            }
        }
    }
    let target = world
        .get_resource::<CrowdGaitTable>()
        .and_then(|t| t.target(usize::from(handoff.archetype), usize::from(handoff.gait)))
        .cloned();
    if let (Some(target), Some(mut animator)) = (target, world.get_mut::<Animator>(rig)) {
        for (name, value) in &target.params {
            animator.set(name, *value);
        }
    }
}

/// Demote a promoted character now: the crowd agent resumes at the character's position with its
/// velocity and heading. `entity` is the promoted link or its [`CrowdCharacterBody`]. Returns the
/// agent.
///
/// An explicit demote stays demoted until the agent leaves [`CrowdPromotion::radius_m`] of every
/// player (or is explicitly promoted again).
///
/// # Errors
///
/// [`CrowdPromotionError::ClientSide`], or [`CrowdPromotionError::NotPromoted`].
pub fn demote_entity(world: &mut World, entity: Entity) -> Result<u32, CrowdPromotionError> {
    if is_client(world) {
        return Err(CrowdPromotionError::ClientSide);
    }
    let agent = world
        .get_resource::<CrowdPromotionState>()
        .and_then(|s| s.agent_of(entity))
        .ok_or(CrowdPromotionError::NotPromoted(entity))?;
    demote_agent(world, agent, true);
    Ok(agent)
}

fn demote_agent(world: &mut World, agent: u32, explicit: bool) {
    let _span = tracing::debug_span!("crowd.demote", agent).entered();
    let Some(entry) = world
        .resource_mut::<CrowdPromotionState>()
        .promoted
        .remove(&agent)
    else {
        return;
    };
    let alive = world.get_entity(entry.entity).is_ok();
    let body = entry.body.filter(|b| world.get_entity(*b).is_ok());
    let before_pos = if alive {
        world.get::<Transform>(entry.entity).map(|t| t.translation)
    } else {
        None
    };
    let velocity = body
        .and_then(|b| world.get::<CharacterState>(b))
        .or_else(|| world.get::<CharacterState>(entry.entity))
        .map_or(entry.velocity, |s| s.velocity);
    if alive {
        let hooks = world
            .get_resource::<CrowdPromotionHooks>()
            .copied()
            .unwrap_or_default();
        if let Some(hook) = hooks.on_demote {
            hook(world, entry.entity);
        }
    }
    let still_alive = world.get_entity(entry.entity).is_ok();
    let link_transform = if still_alive {
        world.get::<Transform>(entry.entity).copied()
    } else {
        None
    };
    let body_transform = body.and_then(|b| world.get::<Transform>(b).copied());
    let hook_moved = matches!((before_pos, link_transform), (Some(b), Some(t)) if b != t.translation);
    // The link stays at the feet while promoted; only the body carries the pivot.
    let (position, yaw) = match (link_transform, body_transform) {
        (Some(t), _) if hook_moved => (t.translation, det_yaw_of(t.rotation)),
        (_, Some(b)) => (b.translation - entry.pivot, det_yaw_of(b.rotation)),
        (Some(t), None) => (t.translation, det_yaw_of(t.rotation)),
        (None, None) => (before_pos.unwrap_or(entry.last_position), f32::NAN),
    };
    if still_alive {
        if !hook_moved
            && let Some(b) = body_transform
            && let Some(mut t) = world.get_mut::<Transform>(entry.entity)
        {
            if t.translation != position {
                t.translation = position;
            }
            if t.rotation != b.rotation {
                t.rotation = b.rotation;
            }
        }
        if let Ok(mut e) = world.get_entity_mut(entry.entity) {
            e.remove::<(CrowdPromoted, CrowdHandoff, CrowdPoseHandoff)>();
        }
        restore_rig_pose(world, entry.entity);
    }
    if let Some(b) = entry.body {
        release_character_body(world, entry.entity, b);
    }
    if let Some(mut crowd) = world.get_resource_mut::<CrowdAnimation>() {
        let id = CrowdAgentId(agent);
        crowd.0.set_motion(id, position, velocity);
        // A NaN phase keeps the agent's own phase.
        crowd.0.set_playback(id, yaw, f32::NAN);
        crowd.0.set_suspended(id, false);
    }
    hide_members(world, agent, false);
    let mut state = world.resource_mut::<CrowdPromotionState>();
    if explicit {
        state.demote_hold.insert(agent);
    }
    state.counters.demotions += 1;
}

/// Server or offline: each promoted link with a character body takes the body's capsule centre
/// minus the pivot (the feet) and the body's rotation. A link that another system moved since
/// the last sync (a ragdoll get-up snapping the rig origin, a teleport) leads instead: the body
/// moves to the link plus the pivot and takes its rotation. Writes only changed values, so a
/// still character's record is not marked changed.
fn sync_body_links(world: &mut World) {
    let rows: Vec<(u32, Promoted)> = match world.get_resource::<CrowdPromotionState>() {
        Some(state) => state
            .promoted
            .iter()
            .filter(|(_, p)| p.body.is_some())
            .map(|(&agent, p)| (agent, *p))
            .collect(),
        None => return,
    };
    for (agent, promoted) in rows {
        let Promoted {
            entity: link,
            body: Some(body),
            pivot,
            synced,
            ..
        } = promoted
        else {
            continue;
        };
        let (Some(l), Some(b)) = (
            world.get::<Transform>(link).copied(),
            world.get::<Transform>(body).copied(),
        ) else {
            continue;
        };
        let now = if (l.translation, l.rotation) == synced {
            let feet = b.translation - pivot;
            if let Some(mut t) = world.get_mut::<Transform>(link) {
                if t.translation != feet {
                    t.translation = feet;
                }
                if t.rotation != b.rotation {
                    t.rotation = b.rotation;
                }
            }
            (feet, b.rotation)
        } else {
            let centre = l.translation + pivot;
            if let Some(mut t) = world.get_mut::<Transform>(body) {
                if t.translation != centre {
                    t.translation = centre;
                }
                if t.rotation != l.rotation {
                    t.rotation = l.rotation;
                }
            }
            (l.translation, l.rotation)
        };
        if let Some(p) = world
            .resource_mut::<CrowdPromotionState>()
            .promoted
            .get_mut(&agent)
        {
            p.synced = now;
        }
    }
}

/// The fixed-step promotion pass (server or offline; nothing on a client): track promoted
/// characters, demote the ones past their timer or asked for, then promote gameplay requests and
/// the nearest agents in range up to the cap.
pub fn crowd_promotion_step(world: &mut World) {
    if is_client(world) || !world.contains_resource::<CrowdAnimation>() {
        return;
    }
    let Some(settings) = world.get_resource::<CrowdPromotion>().cloned() else {
        return;
    };
    let _span = tracing::info_span!("crowd.promotion_step").entered();
    world.init_resource::<CrowdPromotionState>();
    let dt = fixed_dt(world);
    world.resource_mut::<CrowdPromotionState>().step += 1;
    let players = players(world);

    // 1. Track the promoted characters.
    let tracked: Vec<(u32, Entity, Option<Entity>)> = world
        .resource::<CrowdPromotionState>()
        .promoted
        .iter()
        .map(|(a, p)| (*a, p.entity, p.body))
        .collect();
    let mut auto_demote = Vec::new();
    for (agent, entity, body) in tracked {
        let link_at = world.get::<Transform>(entity).map(|t| t.translation);
        let body_at = body.map(|b| world.get::<Transform>(b).map(|t| t.translation));
        let mut state = world.resource_mut::<CrowdPromotionState>();
        let Some(entry) = state.promoted.get_mut(&agent) else {
            continue;
        };
        let feet = match (link_at, body_at) {
            (Some(_), Some(Some(centre))) => Some(centre - entry.pivot),
            (Some(at), None) => Some(at),
            _ => None,
        };
        let Some(feet) = feet else {
            // The link or the body is gone: the agent comes back where it was last seen.
            auto_demote.push(agent);
            continue;
        };
        entry.velocity = (feet - entry.last_position) / dt;
        entry.last_position = feet;
        let far = nearest_distance(feet, &players).is_none_or(|d| d > settings.demote_radius_m);
        entry.outside_s = if far { entry.outside_s + dt } else { 0.0 };
        if far && entry.outside_s >= settings.demote_after_s.max(0.0) {
            auto_demote.push(agent);
        }
    }
    let asked: Vec<Entity> = std::mem::take(&mut world.resource_mut::<CrowdPromotionState>().demote_requests);
    let mut explicit_demote = Vec::new();
    for entity in asked {
        if let Some(agent) = world.resource::<CrowdPromotionState>().agent_of(entity) {
            explicit_demote.push(agent);
        }
    }
    explicit_demote.sort_unstable();
    explicit_demote.dedup();
    auto_demote.sort_unstable();
    auto_demote.dedup();
    auto_demote.retain(|a| explicit_demote.binary_search(a).is_err());
    for agent in auto_demote {
        demote_agent(world, agent, false);
    }
    for agent in explicit_demote {
        demote_agent(world, agent, true);
    }

    // 2. Gameplay requests, then proximity.
    let links = links(world);
    let requests: Vec<(u32, PromotionReason)> =
        std::mem::take(&mut world.resource_mut::<CrowdPromotionState>().requests);
    for (agent, reason) in requests {
        if let Err(e) = promote_with(world, agent, reason, &settings, links.get(&agent).copied()) {
            tracing::debug!(target: "crowd.promotion_refused", agent, "{e}");
        }
    }

    // Release explicit demote holds once the agent has left `radius_m` of every player.
    let held: Vec<u32> = world
        .resource::<CrowdPromotionState>()
        .demote_hold
        .iter()
        .copied()
        .collect();
    if !held.is_empty() {
        let release: Vec<u32> = {
            let crowd = &world.resource::<CrowdAnimation>().0;
            held.into_iter()
                .filter(|&a| {
                    crowd.agent_state(CrowdAgentId(a)).is_none_or(|s| {
                        nearest_distance(s.position, &players).is_none_or(|d| d > settings.radius_m)
                    })
                })
                .collect()
        };
        let mut state = world.resource_mut::<CrowdPromotionState>();
        for a in release {
            state.demote_hold.remove(&a);
        }
    }

    let room = settings
        .max_promoted
        .saturating_sub(world.resource::<CrowdPromotionState>().promoted.len());
    if room == 0 || players.is_empty() {
        return;
    }
    let candidates: Vec<(u32, Vec3)> = {
        let crowd = &world.resource::<CrowdAnimation>().0;
        let state = world.resource::<CrowdPromotionState>();
        (0..crowd.len() as u32)
            .filter(|a| !crowd.is_suspended(CrowdAgentId(*a)) && !state.demote_hold.contains(a))
            .filter_map(|a| crowd.agent_state(CrowdAgentId(a)).map(|s| (a, s.position)))
            .collect()
    };
    for (agent, _) in select_nearest(&candidates, &players, settings.radius_m, room) {
        if let Err(e) = promote_with(
            world,
            agent,
            PromotionReason::Proximity,
            &settings,
            links.get(&agent).copied(),
        ) {
            tracing::debug!(target: "crowd.promotion_refused", agent, "{e}");
        }
    }
}

/// Server (or offline) link records: each [`CrowdAgentLink`] that is not promoted takes its
/// agent's position and heading on the steps the agent's LOD interval updated it (so a far
/// agent's record changes, and is sent, at its own cadence); each promoted link with a
/// [`CrowdCharacterBody`] takes the body's feet position and rotation. Nothing on a client.
pub fn publish_crowd_links(world: &mut World) {
    if is_client(world) {
        return;
    }
    sync_body_links(world);
    let Some(crowd) = world.get_resource::<CrowdAnimation>() else {
        return;
    };
    let updates: Vec<(u32, Vec3, f32)> = {
        let crowd = &crowd.0;
        (0..crowd.len() as u32)
            .filter(|a| crowd.was_updated(CrowdAgentId(*a)))
            .filter_map(|a| crowd.agent_state(CrowdAgentId(a)).map(|s| (a, s.position, s.yaw)))
            .collect()
    };
    if updates.is_empty() {
        return;
    }
    let mut q = world.query_filtered::<(&CrowdAgentLink, &mut Transform), Without<CrowdPromoted>>();
    for (link, mut t) in q.iter_mut(world) {
        let Ok(i) = updates.binary_search_by_key(&link.agent, |u| u.0) else {
            continue;
        };
        let (_, position, yaw) = updates[i];
        let rotation = det_yaw_quat(yaw);
        if t.translation != position || t.rotation != rotation {
            t.translation = position;
            t.rotation = rotation;
        }
    }
}

/// Fades each promoted `Animator`'s evaluated pose from the crowd's pose (`Update`, after the
/// animators evaluate); the fade component is removed when it ends.
pub fn fade_promoted_poses(
    mut commands: Commands,
    time: Option<Res<Time>>,
    mut q: Query<(Entity, &mut CrowdPoseHandoff, Option<&mut Animator>)>,
) {
    let dt = time.map_or(0.0, |t| t.delta_secs());
    for (entity, mut handoff, animator) in &mut q {
        let w = handoff.weight();
        if let Some(mut animator) = animator
            && w > 0.0
            && !handoff.pose.is_empty()
        {
            animator.evaluated_pose_mut().blend_from(&handoff.pose, w);
        }
        if w <= 0.0 {
            commands.entity(entity).remove::<CrowdPoseHandoff>();
        } else if dt.is_finite() {
            handoff.elapsed_s += dt.max(0.0);
        }
    }
}

/// One promoted character in [`promotion_status`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PromotedRow {
    /// The agent.
    pub agent: u32,
    /// Its character entity (the link).
    pub entity: Entity,
    /// Its character body ([`CrowdCharacterBody`]), when it has one.
    pub body: Option<Entity>,
    /// Why.
    pub reason: PromotionReason,
    /// The promotion step it was promoted at.
    pub at_step: u64,
    /// Seconds it has been beyond the demotion radius.
    pub outside_s: f32,
    /// Its position at the last step.
    pub position: Vec3,
}

/// `crowd.promotion_status`: settings, the promoted list and counters.
#[derive(Clone, Debug, PartialEq)]
pub struct PromotionStatus {
    /// The settings.
    pub settings: CrowdPromotion,
    /// Promoted characters, in agent order.
    pub promoted: Vec<PromotedRow>,
    /// Promotion steps run.
    pub step: u64,
    /// Counters.
    pub counters: CrowdPromotionCounters,
    /// Agents in the crowd.
    pub agents: usize,
}

/// The promotion status, or `None` without [`CrowdPromotion`] and [`CrowdAnimation`].
#[must_use]
pub fn promotion_status(world: &World) -> Option<PromotionStatus> {
    let settings = world.get_resource::<CrowdPromotion>()?.clone();
    let agents = world.get_resource::<CrowdAnimation>()?.0.len();
    let state = world.get_resource::<CrowdPromotionState>();
    let promoted = state
        .map(|s| {
            s.promoted
                .iter()
                .map(|(agent, p)| PromotedRow {
                    agent: *agent,
                    entity: p.entity,
                    body: p.body,
                    reason: p.reason,
                    at_step: p.at_step,
                    outside_s: p.outside_s,
                    position: p.last_position,
                })
                .collect()
        })
        .unwrap_or_default();
    Some(PromotionStatus {
        settings,
        promoted,
        step: state.map_or(0, |s| s.step),
        counters: state.map(|s| s.counters).unwrap_or_default(),
        agents,
    })
}

/// The color of LOD tier `tier` in the debug view (green, yellow, orange, red, then gray).
#[must_use]
pub fn tier_color(tier: usize) -> Color {
    match tier {
        0 => Color::rgb(0.2, 1.0, 0.35),
        1 => Color::rgb(1.0, 0.9, 0.2),
        2 => Color::rgb(1.0, 0.5, 0.1),
        3 => Color::rgb(1.0, 0.15, 0.1),
        _ => Color::rgb(0.5, 0.5, 0.5),
    }
}

/// One agent of the debug view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CrowdDebugRow {
    /// The agent.
    pub agent: u32,
    /// Where it is drawn: the agent's position, or its character's while promoted.
    pub position: Vec3,
    /// Its LOD tier at the last crowd step.
    pub tier: usize,
    /// Whether it is promoted (suspended in this process's crowd).
    pub promoted: bool,
    /// The color: [`PROMOTED_COLOR`] or [`tier_color`].
    pub color: Color,
}

/// The rows of the debug view, in agent order.
#[must_use]
pub fn crowd_debug_rows(world: &World) -> Vec<CrowdDebugRow> {
    let Some(crowd) = world.get_resource::<CrowdAnimation>() else {
        return Vec::new();
    };
    debug_rows(&crowd.0, world.get_resource::<CrowdPromotionState>())
}

fn debug_rows(
    crowd: &regia_animation::CrowdAnimator,
    state: Option<&CrowdPromotionState>,
) -> Vec<CrowdDebugRow> {
    (0..crowd.len() as u32)
        .filter_map(|agent| {
            let id = CrowdAgentId(agent);
            let s = crowd.agent_state(id)?;
            let promoted = crowd.is_suspended(id);
            let position = state
                .and_then(|st| st.promoted.get(&agent))
                .map_or(s.position, |p| p.last_position);
            Some(CrowdDebugRow {
                agent,
                position,
                tier: s.tier,
                promoted,
                color: if promoted {
                    PROMOTED_COLOR
                } else {
                    tier_color(s.tier)
                },
            })
        })
        .collect()
}

/// Whether [`CrowdDebugView`] is on (a run condition).
#[must_use]
pub fn crowd_debug_view_on(view: Option<Res<CrowdDebugView>>) -> bool {
    view.is_some_and(|v| v.enabled)
}

/// Draws [`CrowdDebugView`] with gizmos: a vertical tick per agent and the radii around each player.
#[cfg(feature = "client")]
pub fn draw_crowd_debug_view(
    crowd: Option<Res<CrowdAnimation>>,
    state: Option<Res<CrowdPromotionState>>,
    settings: Option<Res<CrowdPromotion>>,
    players: Query<&Transform, With<CrowdPromotionPlayer>>,
    mut gizmos: regia_render::gizmos::Gizmos,
) {
    let Some(crowd) = crowd else {
        return;
    };
    let _span = tracing::debug_span!("crowd.debug_view").entered();
    for row in debug_rows(&crowd.0, state.as_deref()) {
        let height = if row.promoted { 2.2 } else { 1.8 };
        gizmos.line(
            row.position,
            row.position + Vec3::new(0.0, height, 0.0),
            row.color,
        );
    }
    let settings = settings.map(|s| s.clone()).unwrap_or_default();
    for t in &players {
        let at = t.translation;
        for (radius, color) in [
            (settings.radius_m, RADIUS_COLOR),
            (settings.demote_radius_m, DEMOTE_RADIUS_COLOR),
        ] {
            if radius.is_finite() && radius > 0.0 {
                gizmos.lineloop(
                    (0..48).map(|i| {
                        let a = i as f32 / 48.0 * std::f32::consts::TAU;
                        at + Vec3::new(radius * a.cos(), 0.05, radius * a.sin())
                    }),
                    color,
                );
            }
        }
    }
}

#[cfg(feature = "net")]
mod net {
    //! The replicated components and the client's follow system.

    use regia_animation::{CrowdAgentId, CrowdAnimation};
    use regia_app::prelude::*;
    use regia_core::math::{Quat, Vec3, det_yaw_of};
    use regia_net::replication::{ReplicateOptions, register_replicated};
    use regia_scene::Transform;

    use super::{
        CrowdAgentLink, CrowdBodyOf, CrowdCharacterBody, CrowdHandoff, CrowdPoseHandoff, CrowdPromoted,
        CrowdPromotion, CrowdPromotionHooks, apply_handoff_to_character, hide_members,
        release_character_body, restore_rig_pose, seed_rig_pose, spawn_character_body,
    };
    use crate::character::{CharacterMovement, CharacterSteppedExternally};

    /// Registers the replicated components (both sides, the same order: it adds to the protocol
    /// hash, so both peers must install the plugin).
    pub(super) fn register(app: &mut App) {
        let world = app.world_mut();
        register_replicated::<CrowdAgentLink>(world, ReplicateOptions::default());
        register_replicated::<CrowdPromoted>(world, ReplicateOptions::default());
        register_replicated::<CrowdHandoff>(world, ReplicateOptions::default());
    }

    /// The previous frame's shown position and rotation of a followed link (client only). The
    /// server keeps a link at the agent's feet while it is promoted, so the shown position is a
    /// feet position on every frame.
    #[derive(Component, Clone, Copy, Debug)]
    pub(super) struct LinkFollow {
        last: Vec3,
        last_rot: Quat,
        /// The promoted link's character body and its pivot (feet to capsule centre).
        body: Option<(Entity, Vec3)>,
    }

    /// Sets the stored hand-off's pivot, when the link has one and it differs.
    fn set_stored_pivot(world: &mut World, link: Entity, pivot: Vec3) {
        if let Some(mut stored) = world.get_mut::<CrowdHandoff>(link)
            && stored.pivot != pivot
        {
            stored.pivot = pivot;
        }
    }

    /// Client, after `on_promote`: a [`CharacterMovement`] on the link moves to a body entity at
    /// the link plus the pivot (the replicated pivot, or `radius + half_height` before the
    /// hand-off arrives), as on the server. The body is marked [`CharacterSteppedExternally`]:
    /// the server steps the capsule, and the client body only follows the interpolated link
    /// (`at`). Returns the body and the pivot.
    fn split_client_body(
        world: &mut World,
        link: Entity,
        agent: u32,
        at: Vec3,
        handoff: &CrowdHandoff,
    ) -> Option<(Entity, Vec3)> {
        let movement = world
            .get::<CharacterMovement>(link)
            .map(CharacterMovement::sanitized)?;
        let mut link_transform = world.get::<Transform>(link).copied()?;
        link_transform.translation = at;
        let pivot = if handoff.pivot.is_finite() && handoff.pivot != Vec3::ZERO {
            handoff.pivot
        } else {
            Vec3::new(0.0, movement.radius + movement.half_height, 0.0)
        };
        let body = spawn_character_body(world, link, agent, at + pivot, link_transform);
        world.entity_mut(body).insert(CharacterSteppedExternally);
        if let Some(mut t) = world.get_mut::<Transform>(link)
            && t.translation != at
        {
            t.translation = at;
        }
        Some((body, pivot))
    }

    /// Client: moves a promoted link's body to the link plus the pivot, with the link's rotation.
    fn follow_body(world: &mut World, body: Entity, pivot: Vec3, at: Vec3, rot: Quat) {
        if let Some(mut t) = world.get_mut::<Transform>(body) {
            let centre = at + pivot;
            if t.translation != centre {
                t.translation = centre;
            }
            if t.rotation != rot {
                t.rotation = rot;
            }
        }
    }

    /// Client: despawns character bodies whose link is gone or no longer names them.
    fn despawn_orphan_bodies(world: &mut World) {
        let mut q = world.query::<(Entity, &CrowdBodyOf)>();
        let orphans: Vec<Entity> = {
            let world: &World = world;
            q.iter(world)
                .filter(|(body, of)| {
                    world
                        .get::<CrowdCharacterBody>(of.link)
                        .is_none_or(|b| b.body != *body)
                })
                .map(|(body, _)| body)
                .collect()
        };
        for body in orphans {
            world.despawn(body);
        }
    }

    struct ClientLinkRow {
        entity: Entity,
        agent: u32,
        at: Vec3,
        rot: Quat,
        promoted: bool,
        handoff: Option<CrowdHandoff>,
        follow: Option<LinkFollow>,
    }

    /// Client, `PostUpdate` after interpolation: a promoted agent's crowd instance is suspended
    /// and hidden (its rig starts from the client crowd's pose and runs the client's
    /// [`CrowdPromotionHooks`]; a capsule `on_promote` adds moves to an unstepped body that
    /// follows the link); every other link's interpolated position and heading drive its crowd
    /// agent, every frame.
    pub(super) fn follow_crowd_links(world: &mut World) {
        if !super::is_client(world) || !world.contains_resource::<CrowdAnimation>() {
            return;
        }
        let _span = tracing::debug_span!("crowd.follow_links").entered();
        despawn_orphan_bodies(world);
        let dt = world
            .get_resource::<Time>()
            .map(|t| t.delta_secs())
            .filter(|d| d.is_finite() && *d > 0.0);
        let blend_s = world.get_resource::<CrowdPromotion>().map_or(0.25, |s| s.blend_s);
        let rows: Vec<ClientLinkRow> = {
            let mut q = world.query::<(
                Entity,
                &CrowdAgentLink,
                &Transform,
                Option<&CrowdPromoted>,
                Option<&CrowdHandoff>,
                Option<&LinkFollow>,
            )>();
            q.iter(world)
                .map(|(entity, link, t, promoted, handoff, follow)| ClientLinkRow {
                    entity,
                    agent: link.agent,
                    at: t.translation,
                    rot: t.rotation,
                    promoted: promoted.is_some(),
                    handoff: handoff.copied(),
                    follow: follow.copied(),
                })
                .collect()
        };
        for row in rows {
            let ClientLinkRow {
                entity,
                agent,
                at,
                rot,
                promoted,
                handoff: replicated_handoff,
                follow,
            } = row;
            let id = CrowdAgentId(agent);
            let was_suspended = world.resource::<CrowdAnimation>().0.is_suspended(id);
            let mut body = follow.and_then(|f| f.body);
            if promoted {
                let handoff = replicated_handoff.unwrap_or_else(|| {
                    let crowd = &world.resource::<CrowdAnimation>().0;
                    crowd.agent_state(id).map_or_else(
                        || CrowdHandoff {
                            agent,
                            position: at,
                            yaw: det_yaw_of(rot),
                            ..CrowdHandoff::default()
                        },
                        |state| CrowdHandoff {
                            agent,
                            position: state.position,
                            velocity: crowd.velocity(id).unwrap_or(Vec3::ZERO),
                            yaw: state.yaw,
                            archetype: u16::try_from(state.archetype).unwrap_or(u16::MAX),
                            gait: u16::try_from(state.gait).unwrap_or(u16::MAX),
                            weight: state.weight,
                            phase: state.phase,
                            tier: u8::try_from(state.tier).unwrap_or(u8::MAX),
                            pivot: Vec3::ZERO,
                        },
                    )
                });
                if !was_suspended {
                    let (pose, globals, palette) = {
                        let crowd = &world.resource::<CrowdAnimation>().0;
                        (
                            crowd.pose(id).cloned(),
                            crowd.globals(id).map(<[_]>::to_vec),
                            crowd.palette(id).map(<[_]>::to_vec),
                        )
                    };
                    if let (Some(pose), Some(globals)) = (pose, globals.clone()) {
                        world.entity_mut(entity).insert(CrowdPoseHandoff {
                            pose,
                            globals,
                            blend_s,
                            elapsed_s: 0.0,
                        });
                    }
                    seed_rig_pose(world, entity, globals, palette);
                    world.resource_mut::<CrowdAnimation>().0.set_suspended(id, true);
                    hide_members(world, agent, true);
                    let hooks = world
                        .get_resource::<CrowdPromotionHooks>()
                        .copied()
                        .unwrap_or_default();
                    // As on the server: the capsule is not placed while `on_promote` runs, so
                    // the hand-off it sees (argument and stored component) has a zero pivot.
                    let promote = CrowdHandoff {
                        pivot: Vec3::ZERO,
                        ..handoff
                    };
                    set_stored_pivot(world, entity, Vec3::ZERO);
                    if let Some(hook) = hooks.on_promote {
                        hook(world, entity, &promote);
                    }
                    body = split_client_body(world, entity, agent, at, &handoff);
                    let placed = CrowdHandoff {
                        pivot: body.map_or(handoff.pivot, |(_, pivot)| pivot),
                        ..handoff
                    };
                    set_stored_pivot(world, entity, placed.pivot);
                    apply_handoff_to_character(world, body.map_or(entity, |(b, _)| b), entity, &placed);
                    if let Some(hook) = hooks.on_placed {
                        hook(world, entity, &placed);
                    }
                }
                if let Some((b, pivot)) = body {
                    follow_body(world, b, pivot, at, rot);
                }
                if let Ok(mut e) = world.get_entity_mut(entity) {
                    e.insert(LinkFollow {
                        last: at,
                        last_rot: rot,
                        body,
                    });
                }
            } else {
                if was_suspended {
                    let hooks = world
                        .get_resource::<CrowdPromotionHooks>()
                        .copied()
                        .unwrap_or_default();
                    if let Some(hook) = hooks.on_demote {
                        hook(world, entity);
                    }
                    if let Ok(mut e) = world.get_entity_mut(entity) {
                        e.remove::<CrowdPoseHandoff>();
                    }
                    if let Some(b) = body
                        .map(|(b, _)| b)
                        .or_else(|| world.get::<CrowdCharacterBody>(entity).map(|b| b.body))
                    {
                        release_character_body(world, entity, b);
                    }
                    body = None;
                    restore_rig_pose(world, entity);
                    world.resource_mut::<CrowdAnimation>().0.set_suspended(id, false);
                    hide_members(world, agent, false);
                }
                let prev = follow.map(|f| f.last);
                let velocity = match (prev, dt) {
                    (Some(last), Some(dt)) => (at - last) / dt,
                    _ => Vec3::NAN,
                };
                let horizontal_speed = if velocity.is_finite() {
                    Vec3::new(velocity.x, 0.0, velocity.z).length()
                } else {
                    0.0
                };
                let rot_changed = follow.is_some_and(|f| f.last_rot != rot);
                {
                    let crowd = &mut world.resource_mut::<CrowdAnimation>().0;
                    crowd.set_motion(id, at, velocity);
                    if was_suspended || (rot_changed && horizontal_speed <= 0.05) {
                        crowd.set_playback(id, det_yaw_of(rot), f32::NAN);
                    }
                }
                if let Ok(mut e) = world.get_entity_mut(entity) {
                    e.insert(LinkFollow {
                        last: at,
                        last_rot: rot,
                        body,
                    });
                }
            }
        }
    }
}
