// SPDX-License-Identifier: MPL-2.0
//! Debug overlays chosen at launch (ADR-13225): a game started with `--debug-overlays
//! colliders,nav_paths,avoidance` (or the `REGIA_DEBUG_OVERLAYS` environment variable, same list)
//! turns the matching gizmo groups on before its first frame. The editor's launch bar and its
//! separate-process play sessions pass the list, so a run on another process or a device draws
//! the overlays the viewport shows.
//!
//! | Name | Gizmo group | Draws |
//! |---|---|---|
//! | `colliders` | `physics` | collider outlines ([`crate::debug_gizmos`]) |
//! | `nav_paths` | `paths` | each agent's remaining path ([`crate::path_debug`]) |
//! | `avoidance` | `avoidance` | each crowd agent's radius, velocity and desired velocity |
//! | `redraw_regions` | none (UI overlay) | the UI subtrees redrawn each frame ([`regia_ui::redraw_regions`], ADR-13273) |
//!
//! The application argument travels inside the dev-launch payload on Android and iOS
//! ([`crate::dev_launch::launch_arguments`]), so every platform reads it the same way. An unknown
//! name is logged and skipped; the known names in the same list still apply. The list only turns
//! groups on: a later `debug.set_gizmos` call can turn any of them off again, and
//! `ui.debug_overlay { redraw_regions: false }` the redraw regions.
//!
//! The avoidance overlay ([`AvoidanceGizmos`], off by default) runs only while its group is
//! enabled and draws at most [`MAX_AVOIDANCE_AGENTS`] agents a frame. It reads the crowd and
//! never writes it, so nothing here feeds a simulation checksum.

use std::f32::consts::FRAC_PI_2;

use regia_app::prelude::*;
use regia_core::math::{Color, Isometry, Quat, Vec3};
use regia_nav::NavCrowd;
use regia_render::gizmos::{
    AppGizmoBuilder, GizmoConfig, GizmoConfigGroup, GizmoConfigStore, Gizmos, PhysicsGizmos,
    gizmo_group_enabled,
};

/// The application argument: `--debug-overlays a,b` or `--debug-overlays=a,b`.
pub const ARG: &str = "--debug-overlays";
/// The environment variable read with the same comma-separated list (separate-process play).
pub const ENV: &str = "REGIA_DEBUG_OVERLAYS";
/// Most crowd agents the avoidance overlay draws in one frame.
pub const MAX_AVOIDANCE_AGENTS: usize = 2_048;
/// The avoidance radius ring.
pub const AVOIDANCE_RADIUS_COLOR: Color = Color::rgb(1.0, 0.75, 0.2);
/// The velocity the crowd step chose.
pub const AVOIDANCE_VELOCITY_COLOR: Color = Color::rgb(0.2, 1.0, 0.45);
/// The velocity the agent wanted before avoidance.
pub const AVOIDANCE_DESIRED_COLOR: Color = Color::rgb(0.35, 0.6, 1.0);

/// Lift above the agent's ground point so the ring and lines do not z-fight the floor.
const LIFT: f32 = 0.05;

/// One overlay a launch can turn on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LaunchOverlay {
    /// Collider outlines (gizmo group `physics`).
    Colliders,
    /// Remaining navigation paths (gizmo group `paths`).
    NavPaths,
    /// Crowd avoidance: radius, velocity and desired velocity (gizmo group `avoidance`).
    Avoidance,
    /// The UI subtrees redrawn each frame, outlined and fading (no gizmo group: a UI overlay).
    RedrawRegions,
}

impl LaunchOverlay {
    /// Every overlay, in list order.
    pub const ALL: [Self; 4] = [
        Self::Colliders,
        Self::NavPaths,
        Self::Avoidance,
        Self::RedrawRegions,
    ];

    /// The name used on the command line and by the agent protocol.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Colliders => "colliders",
            Self::NavPaths => "nav_paths",
            Self::Avoidance => "avoidance",
            Self::RedrawRegions => "redraw_regions",
        }
    }

    /// The overlay called `name`, if any.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|o| o.name() == name)
    }

    /// The gizmo group the overlay turns on (`None` for the UI's redraw regions).
    #[must_use]
    pub const fn gizmo_group(self) -> Option<&'static str> {
        match self {
            Self::Colliders => Some(PhysicsGizmos::NAME),
            Self::NavPaths => Some(crate::path_debug::PathGizmos::NAME),
            Self::Avoidance => Some(AvoidanceGizmos::NAME),
            Self::RedrawRegions => None,
        }
    }
}

/// A parsed overlay list: the known overlays (sorted, no repeats) and the names nobody knows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OverlayList {
    /// The overlays to turn on.
    pub overlays: Vec<LaunchOverlay>,
    /// Names that are not overlays, in the order given.
    pub unknown: Vec<String>,
}

impl OverlayList {
    /// Adds the comma-separated names in `list` (blank entries are ignored).
    pub fn extend_from(&mut self, list: &str) {
        for name in list.split(',').map(str::trim).filter(|n| !n.is_empty()) {
            match LaunchOverlay::from_name(name) {
                Some(overlay) => self.overlays.push(overlay),
                None => self.unknown.push(name.to_string()),
            }
        }
        self.overlays.sort_unstable();
        self.overlays.dedup();
    }
}

/// The overlays named in application `args` (every `--debug-overlays` occurrence) and in the
/// environment value `env`.
#[must_use]
pub fn parse(args: &[String], env: Option<&str>) -> OverlayList {
    let mut list = OverlayList::default();
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if let Some(value) = arg.strip_prefix(ARG).and_then(|rest| rest.strip_prefix('=')) {
            list.extend_from(value);
        } else if arg == ARG {
            match it.next() {
                Some(value) => list.extend_from(value),
                None => list.unknown.push(String::new()),
            }
        }
    }
    if let Some(env) = env {
        list.extend_from(env);
    }
    list
}

/// The application arguments that ask a game to draw `overlays` (empty for none).
#[must_use]
pub fn launch_args(overlays: &[LaunchOverlay]) -> Vec<String> {
    if overlays.is_empty() {
        return Vec::new();
    }
    let names: Vec<&str> = overlays.iter().map(|o| o.name()).collect();
    vec![format!("{ARG}={}", names.join(","))]
}

/// The environment value that asks a game to draw `overlays` (`None` for none).
#[must_use]
pub fn env_value(overlays: &[LaunchOverlay]) -> Option<String> {
    (!overlays.is_empty()).then(|| overlays.iter().map(|o| o.name()).collect::<Vec<_>>().join(","))
}

/// The overlays a launch turned on, as the game read them (a world resource after startup).
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchOverlays {
    /// The overlays read from the arguments and the environment.
    pub list: OverlayList,
}

/// The `avoidance` gizmo group: each crowd agent's radius ring, chosen velocity and desired
/// velocity. Disabled by default.
#[derive(Default, Debug, Clone, Copy)]
pub struct AvoidanceGizmos;

impl GizmoConfigGroup for AvoidanceGizmos {
    const NAME: &'static str = "avoidance";
    fn default_config() -> GizmoConfig {
        GizmoConfig {
            enabled: false,
            ..Default::default()
        }
    }
}

/// Registers the avoidance group and applies the launch's overlay list at startup (added by
/// [`crate::debug_gizmos::DebugGizmosPlugin`]).
#[derive(Default)]
pub struct LaunchOverlaysPlugin;

impl Plugin for LaunchOverlaysPlugin {
    fn build(&self, app: &mut App) {
        app.init_gizmo_group::<AvoidanceGizmos>();
        app.add_systems(Startup, apply_launch_overlays);
        app.add_systems(
            PostUpdate,
            draw_avoidance
                .run_if(gizmo_group_enabled::<AvoidanceGizmos>)
                .after(PostUpdateSet::TransformPropagate),
        );
    }
}

/// Reads the launch's overlay list and turns the matching gizmo groups on.
pub fn apply_launch_overlays(world: &mut World) {
    let args = crate::dev_launch::launch_arguments(world);
    let env = std::env::var(ENV).ok();
    let list = parse(&args, env.as_deref());
    apply_list(world, list);
}

/// Turns on the gizmo groups of `list` (and the UI redraw regions) and records it as
/// [`LaunchOverlays`].
pub fn apply_list(world: &mut World, list: OverlayList) {
    for name in &list.unknown {
        tracing::warn!(target: "regia_framework", "{ARG}: unknown overlay {name:?} (known: colliders, nav_paths, avoidance, redraw_regions)");
    }
    if list.overlays.contains(&LaunchOverlay::RedrawRegions) {
        // The UI extract reads the switch each frame; a world without UI never extracts.
        match world.get_resource_mut::<regia_ui::redraw_regions::UiRedrawRegions>() {
            Some(mut regions) => regions.enabled = true,
            None => world.insert_resource(regia_ui::redraw_regions::UiRedrawRegions::on()),
        }
    }
    let groups: Vec<&'static str> = list.overlays.iter().filter_map(|o| o.gizmo_group()).collect();
    if let Some(mut store) = world.get_resource_mut::<GizmoConfigStore>() {
        for group in groups {
            if !store.set_enabled(group, true) {
                tracing::warn!(target: "regia_framework", "{ARG}: gizmo group {group:?} is not registered");
            }
        }
    } else if !groups.is_empty() {
        // A headless server has no renderer: nothing to draw, not a mistake.
        tracing::debug!(target: "regia_framework", "{ARG}: no gizmo store, overlays not drawn");
    }
    if !list.overlays.is_empty() {
        tracing::info!(target: "regia_framework", "launch debug overlays: {:?}", list.overlays);
    }
    world.insert_resource(LaunchOverlays { list });
}

/// Draws one crowd agent's avoidance state into `gizmos`.
fn draw_agent(
    gizmos: &mut Gizmos<AvoidanceGizmos>,
    position: Vec3,
    radius: f32,
    velocity: Vec3,
    desired: Vec3,
) {
    if !position.is_finite() {
        return;
    }
    let at = position + Vec3::Y * LIFT;
    if radius.is_finite() && radius > 0.0 {
        // A circle lies in its local XY plane: a quarter turn about X lays it on the ground.
        let flat = Isometry::new(Quat::from_rotation_x(FRAC_PI_2), at);
        gizmos.circle(flat, radius, AVOIDANCE_RADIUS_COLOR);
    }
    if velocity.is_finite() && velocity != Vec3::ZERO {
        gizmos.line(at, at + velocity, AVOIDANCE_VELOCITY_COLOR);
    }
    if desired.is_finite() && desired != Vec3::ZERO {
        gizmos.line(at, at + desired, AVOIDANCE_DESIRED_COLOR);
    }
}

/// Runtime avoidance drawing; scheduled only while the `avoidance` group is enabled.
pub(crate) fn draw_avoidance(crowd: Option<Res<NavCrowd>>, mut gizmos: Gizmos<AvoidanceGizmos>) {
    let _span = tracing::trace_span!("avoidance_debug_draw").entered();
    let Some(crowd) = crowd else {
        return;
    };
    for agent in crowd.agents().iter().take(MAX_AVOIDANCE_AGENTS) {
        draw_agent(
            &mut gizmos,
            agent.position(),
            agent.params().radius,
            agent.velocity(),
            agent.desired_velocity(),
        );
    }
}

#[cfg(test)]
mod tests {
    use regia_nav::{CrowdAgentParams, NavCrowdConfig, NavMeshBuilder};
    use regia_render::gizmos::{GizmoPlugin, GizmoStorage};

    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn the_list_parses_from_both_argument_forms_and_the_environment() {
        let list = parse(
            &args(&[
                "--seed",
                "7",
                "--debug-overlays=avoidance,colliders",
                "--debug-overlays",
                "nav_paths",
                "--debug-overlays=redraw_regions",
            ]),
            None,
        );
        assert_eq!(list.overlays, LaunchOverlay::ALL.to_vec());
        assert!(list.unknown.is_empty());
        let env = parse(&[], Some(" colliders , ,bogus,colliders"));
        assert_eq!(env.overlays, vec![LaunchOverlay::Colliders]);
        assert_eq!(env.unknown, vec!["bogus".to_string()]);
        assert_eq!(
            parse(&args(&["--debug-overlays-x=colliders"]), None),
            OverlayList::default()
        );
        // The editor's own encoding reads back to the same list.
        let all = LaunchOverlay::ALL;
        assert_eq!(parse(&launch_args(&all), None).overlays, all.to_vec());
        assert_eq!(parse(&[], env_value(&all).as_deref()).overlays, all.to_vec());
        assert!(launch_args(&[]).is_empty());
        assert_eq!(env_value(&[]), None);
    }

    fn crowd_app() -> App {
        let h = 6.0;
        let floor = [
            [
                Vec3::new(-h, 0.0, -h),
                Vec3::new(h, 0.0, -h),
                Vec3::new(h, 0.0, h),
            ],
            [
                Vec3::new(-h, 0.0, -h),
                Vec3::new(h, 0.0, h),
                Vec3::new(-h, 0.0, h),
            ],
        ];
        let mesh = NavMeshBuilder::default().build(&floor).expect("floor");
        let mut crowd = NavCrowd::new(NavCrowdConfig::default()).expect("config");
        let id = crowd
            .add_agent(&mesh, Vec3::new(-2.0, 0.0, 0.0), CrowdAgentParams::default())
            .expect("on the mesh");
        crowd
            .set_target(&mesh, id, Vec3::new(3.0, 0.0, 0.0))
            .expect("target");
        for _ in 0..10 {
            crowd.step(&mesh);
        }
        let mut app = App::new();
        // The debug gizmo plugin adds the launch overlay plugin.
        app.add_plugins(GizmoPlugin)
            .add_plugins(crate::debug_gizmos::DebugGizmosPlugin);
        app.insert_resource(crowd);
        app
    }

    /// PIE-12: a launch list turns the groups on before the first frame, and the avoidance overlay
    /// then draws the crowd; without the list nothing is drawn.
    #[test]
    fn a_launch_list_turns_the_overlays_on_and_avoidance_draws_the_crowd() {
        let mut off = crowd_app();
        apply_list(off.world_mut(), OverlayList::default());
        off.run_schedule(PostUpdate);
        assert!(off.world().resource::<GizmoStorage<AvoidanceGizmos>>().is_empty());

        let mut on = crowd_app();
        let list = parse(
            &args(&["--debug-overlays=colliders,nav_paths,avoidance,redraw_regions"]),
            None,
        );
        apply_list(on.world_mut(), list);
        let store = on.world().resource::<GizmoConfigStore>();
        for overlay in LaunchOverlay::ALL {
            let Some(group) = overlay.gizmo_group() else {
                continue;
            };
            let config = store.config_by_name(group).expect("registered");
            assert!(config.enabled, "{overlay:?} on");
        }
        let regions = on
            .world()
            .get_resource::<regia_ui::redraw_regions::UiRedrawRegions>();
        assert!(regions.is_some_and(|r| r.enabled), "redraw regions on");
        assert!(
            off.world()
                .get_resource::<regia_ui::redraw_regions::UiRedrawRegions>()
                .is_none(),
            "no list, no UI overlay"
        );
        on.run_schedule(PostUpdate);
        assert!(!on.world().resource::<GizmoStorage<AvoidanceGizmos>>().is_empty());
        assert_eq!(
            on.world().resource::<LaunchOverlays>().list.overlays,
            LaunchOverlay::ALL.to_vec()
        );
    }
}
