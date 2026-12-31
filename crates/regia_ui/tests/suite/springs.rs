// SPDX-License-Identifier: MPL-2.0
//! Springs on `UiTween`: a new target in mid-flight keeps value and velocity (ADR-16721). Headless, game
//! time advances by a fixed step per update, nothing reads a wall clock.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_ui::prelude::*;
use regia_ui::{
    ActiveTheme, BackgroundKind, Ease, Reveal, Spring, SpringTween, Tween, TweenPlan, TweenProperty,
    TweenValue, UiTransform, UiTween, UiTweenFinished, spring_hide, spring_show, spring_to,
};

const STEP: f32 = 0.01;
const SPRING: Spring = Spring {
    stiffness: 230.0,
    damping: 22.0,
    ..Spring::DEFAULT
};

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(STEP)));
    app
}

fn width_node(app: &mut App, width: f32) -> Entity {
    let mut style = NodeStyle::default();
    style.0.size[0] = Dimension::Points(width);
    app.world_mut().spawn(style).id()
}

fn width(app: &App, e: Entity) -> f32 {
    match app.world().get::<NodeStyle>(e).unwrap().0.size[0] {
        Dimension::Points(w) => w,
        other => panic!("width {other:?}"),
    }
}

fn opacity(app: &App, e: Entity) -> f32 {
    app.world().get::<Opacity>(e).unwrap().0
}

fn updates(app: &mut App, n: usize) {
    for _ in 0..n {
        app.update();
    }
}

fn finishes(app: &App, e: Entity) -> usize {
    app.world()
        .resource::<Messages<UiTweenFinished>>()
        .iter_current_update_messages()
        .filter(|m| m.entity == e)
        .count()
}

/// Runs until the tween is gone and returns how many finish messages came (capped, no clock).
fn run_to_rest(app: &mut App, e: Entity) -> usize {
    let mut seen = 0;
    for _ in 0..2000 {
        app.update();
        seen += finishes(app, e);
        if app.world().get::<UiTween>(e).is_none() {
            return seen;
        }
    }
    panic!("the spring did not come to rest");
}

fn px(v: f32) -> TweenValue {
    TweenValue::Number(v)
}

fn velocity(app: &App, e: Entity) -> f32 {
    match app.world().get::<UiTween>(e).unwrap().springs()[0].velocity() {
        TweenValue::Number(v) => v,
        TweenValue::Color(_) => panic!("a number spring"),
    }
}

/// Speed on screen between two updates, in px per second.
fn step_speed(app: &mut App, e: Entity) -> f32 {
    let before = width(app, e);
    app.update();
    (width(app, e) - before) / STEP
}

#[test]
fn a_spring_follows_the_closed_form_and_finishes_once_on_its_target() {
    let mut app = app();
    let e = width_node(&mut app, 25.0);
    app.update();
    spring_to(TweenProperty::Width, px(131.0), SPRING)(app.world_mut().entity_mut(e));
    for i in 1..=20 {
        app.update();
        let want = SPRING.sample(25.0, 131.0, 0.0, i as f32 * STEP).value;
        assert!(
            (width(&app, e) - want).abs() < 1e-2,
            "step {i}: {} vs {want}",
            width(&app, e)
        );
    }
    assert_eq!(run_to_rest(&mut app, e), 1, "one completion message");
    assert_eq!(width(&app, e), 131.0, "ends exactly on the target");
}

#[test]
fn a_new_target_in_flight_keeps_value_and_velocity() {
    let mut app = app();
    let e = width_node(&mut app, 25.0);
    app.update();
    spring_to(TweenProperty::Width, px(131.0), SPRING)(app.world_mut().entity_mut(e));
    updates(&mut app, 8);
    let (at, speed) = (width(&app, e), velocity(&app, e));
    assert!(speed > 300.0, "in full flight: {speed}");

    // Back to where it came from: the hard case, the target is behind.
    spring_to(TweenProperty::Width, px(25.0), SPRING)(app.world_mut().entity_mut(e));
    assert_eq!(velocity(&app, e), speed, "the velocity carries over");
    assert_eq!(
        app.world().get::<UiTween>(e).unwrap().springs().len(),
        1,
        "one spring per property"
    );
    app.update();
    let want = SPRING.sample(at, 25.0, speed, STEP).value;
    assert!((width(&app, e) - want).abs() < 1e-3);
    assert!(width(&app, e) > at, "it coasts on before it turns round");

    assert_eq!(
        run_to_rest(&mut app, e),
        1,
        "the replaced target sends no message of its own"
    );
    assert_eq!(width(&app, e), 25.0);
}

#[test]
fn the_same_target_again_does_not_disturb_the_motion() {
    let run = |repeat: bool| {
        let mut app = app();
        let e = width_node(&mut app, 25.0);
        app.update();
        let mut trace = Vec::new();
        for i in 0..40 {
            if i == 0 || repeat {
                spring_to(TweenProperty::Width, px(131.0), SPRING)(app.world_mut().entity_mut(e));
            }
            app.update();
            trace.push(width(&app, e));
        }
        trace
    };
    for (i, (once, every_frame)) in run(false).into_iter().zip(run(true)).enumerate() {
        assert!(
            (once - every_frame).abs() < 2e-2,
            "step {i}: {once} vs {every_frame}"
        );
    }
}

#[test]
fn a_spring_takes_over_a_fixed_duration_tween_at_its_speed() {
    let mut app = app();
    let e = width_node(&mut app, 0.0);
    app.world_mut().entity_mut(e).insert(UiTween::new(
        Tween::to(TweenProperty::Width, px(400.0), 1.0).ease(Ease::CubicInOut),
    ));
    updates(&mut app, 45);
    let before = step_speed(&mut app, e);
    spring_to(TweenProperty::Width, px(100.0), SPRING)(app.world_mut().entity_mut(e));
    app.update();
    let taken = velocity(&app, e);
    let decel = SPRING.stiffness * 100.0 * STEP + SPRING.damping * before * STEP;
    assert!(
        (taken - before).abs() < decel * 1.5,
        "{before} px/s became {taken}"
    );
    assert!(taken > 0.5 * before, "{before} px/s became {taken}");
    assert_eq!(run_to_rest(&mut app, e), 1);
    assert_eq!(width(&app, e), 100.0, "the old plan no longer writes the width");
}

#[test]
fn a_takeover_leaves_the_other_properties_of_the_plan_alone() {
    let mut app = app();
    let e = width_node(&mut app, 0.0);
    app.world_mut()
        .entity_mut(e)
        .insert(UiTween::new(TweenPlan::Parallel(vec![
            Tween::to(TweenProperty::Width, px(100.0), 0.5).into(),
            Tween::to(TweenProperty::Height, px(100.0), 0.5)
                .from(px(0.0))
                .into(),
        ])));
    updates(&mut app, 10);
    spring_to(TweenProperty::Width, px(20.0), SPRING)(app.world_mut().entity_mut(e));
    updates(&mut app, 15);
    let height = app.world().get::<NodeStyle>(e).unwrap().0.size[1];
    assert!(
        matches!(height, Dimension::Points(h) if (h - 50.0).abs() < 0.1),
        "{height:?}"
    );
    run_to_rest(&mut app, e);
    assert_eq!(width(&app, e), 20.0);
    assert_eq!(
        app.world().get::<NodeStyle>(e).unwrap().0.size[1],
        Dimension::Points(100.0)
    );
}

#[test]
fn a_hide_that_becomes_a_show_turns_round_and_stays_visible() {
    let mut app = app();
    let e = app.world_mut().spawn((NodeStyle::default(), Opacity(1.0))).id();
    app.update();
    spring_hide(Reveal::Slide([0.0, 40.0]), SPRING)(app.world_mut().entity_mut(e));
    updates(&mut app, 10);
    let (faded, moved) = (
        opacity(&app, e),
        app.world().get::<UiTransform>(e).unwrap().translate[1],
    );
    assert!(faded < 0.8 && moved > 5.0, "{faded} {moved}");

    spring_show(Reveal::Fade, SPRING)(app.world_mut().entity_mut(e));
    app.update();
    assert!((opacity(&app, e) - faded).abs() < 0.2, "no jump to either end");
    assert_eq!(run_to_rest(&mut app, e), 1);
    assert_eq!(opacity(&app, e), 1.0);
    assert_ne!(app.world().get::<NodeStyle>(e).unwrap().0.display, Display::None);
    let moved = app.world().get::<UiTransform>(e).map_or(0.0, |t| t.translate[1]);
    assert_eq!(moved, 0.0, "the slide went back too");
}

#[test]
fn a_hide_ends_out_of_the_layout_and_a_show_brings_it_back() {
    let mut app = app();
    let e = app.world_mut().spawn((NodeStyle::default(), Opacity(1.0))).id();
    spring_hide(Reveal::Fade, SPRING)(app.world_mut().entity_mut(e));
    run_to_rest(&mut app, e);
    assert_eq!(app.world().get::<NodeStyle>(e).unwrap().0.display, Display::None);
    assert_eq!(opacity(&app, e), 0.0);
    spring_show(Reveal::Fade, SPRING)(app.world_mut().entity_mut(e));
    app.update();
    assert_ne!(app.world().get::<NodeStyle>(e).unwrap().0.display, Display::None);
    assert!(opacity(&app, e) < 0.2, "fades in from transparent");
    run_to_rest(&mut app, e);
    assert_eq!(opacity(&app, e), 1.0);
}

#[test]
fn reduced_motion_jumps_to_the_target() {
    let mut app = app();
    app.update();
    app.world_mut().resource_mut::<ActiveTheme>().reduced_motion = true;
    let e = width_node(&mut app, 25.0);
    // Also for a tween whose plan has its own reduced form: a spring has none.
    let mut tween = UiTween::spring(SpringTween::to(TweenProperty::Width, px(131.0), SPRING));
    tween.follows_reduced_motion = true;
    app.world_mut().entity_mut(e).insert(tween);
    app.update();
    assert_eq!(width(&app, e), 131.0);
    assert_eq!(finishes(&app, e), 1);
    assert!(app.world().get::<UiTween>(e).is_none());
}

#[test]
fn a_flick_starts_at_the_given_velocity() {
    let mut app = app();
    let e = width_node(&mut app, 50.0);
    app.world_mut().entity_mut(e).insert(UiTween::spring(
        SpringTween::to(TweenProperty::Width, px(50.0), SPRING).with_velocity(800.0),
    ));
    app.update();
    let want = SPRING.sample(50.0, 50.0, 800.0, STEP).value;
    assert!((width(&app, e) - want).abs() < 1e-3);
    run_to_rest(&mut app, e);
    assert_eq!(width(&app, e), 50.0);
}

#[test]
fn an_overshoot_never_writes_what_the_property_cannot_hold() {
    let mut app = app();
    let e = width_node(&mut app, 100.0);
    let bouncy = Spring::new(200.0, 4.0);
    app.world_mut().entity_mut(e).insert((
        Opacity(0.0),
        Background {
            kind: BackgroundKind::Color(UiColor([1.0, 1.0, 1.0, 1.0])),
        },
    ));
    for (property, to) in [
        (TweenProperty::Width, px(0.0)),
        (TweenProperty::Opacity, px(1.0)),
        (
            TweenProperty::Background,
            TweenValue::Color(UiColor([0.0, 0.5, 0.0, 1.0])),
        ),
    ] {
        spring_to(property, to, bouncy)(app.world_mut().entity_mut(e));
    }
    for _ in 0..200 {
        app.update();
        assert!(width(&app, e) >= 0.0);
        assert!((0.0..=1.0).contains(&opacity(&app, e)));
        if let BackgroundKind::Color(c) = &app.world().get::<Background>(e).unwrap().kind {
            assert!(c.0.iter().all(|v| *v >= 0.0) && c.0[3] <= 1.0, "{c:?}");
        }
    }
    run_to_rest(&mut app, e);
    assert_eq!(
        app.world().get::<Background>(e).unwrap().kind,
        BackgroundKind::Color(UiColor([0.0, 0.5, 0.0, 1.0]))
    );
}

#[test]
fn a_paused_clock_holds_a_spring() {
    let mut app = app();
    let e = width_node(&mut app, 25.0);
    spring_to(TweenProperty::Width, px(131.0), SPRING)(app.world_mut().entity_mut(e));
    updates(&mut app, 5);
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    // The clock's last step still counts once.
    app.update();
    let held = width(&app, e);
    updates(&mut app, 10);
    assert_eq!(width(&app, e), held);
    assert!(app.world().get::<UiTween>(e).is_some());
}

/// Gives a new target in the very frame the tween ends, from a command that applies before the tween's
/// own removal.
#[test]
fn a_target_given_in_the_last_frame_is_not_lost() {
    #[derive(Resource)]
    struct Node(Entity);
    fn follow(node: Res<Node>, tweens: Query<&UiTween>, mut commands: Commands, mut sent: Local<bool>) {
        let last = tweens
            .get(node.0)
            .is_ok_and(|t| t.elapsed > 0.0 && t.duration() - t.elapsed <= STEP);
        if last && !*sent {
            *sent = true;
            commands
                .entity(node.0)
                .queue(spring_to(TweenProperty::Width, TweenValue::Number(60.0), SPRING));
        }
    }
    let mut app = app();
    let e = width_node(&mut app, 0.0);
    app.insert_resource(Node(e));
    app.add_systems(Update, follow);
    app.world_mut()
        .entity_mut(e)
        .insert(UiTween::new(Tween::to(TweenProperty::Width, px(100.0), 0.1)));
    updates(&mut app, 300);
    assert_eq!(width(&app, e), 60.0);
    assert!(app.world().get::<UiTween>(e).is_none());
}

#[test]
fn a_node_despawned_as_its_tween_ends_is_no_error() {
    fn drop_ended(mut ended: MessageReader<UiTweenFinished>, mut commands: Commands) {
        for m in ended.read() {
            commands.entity(m.entity).despawn();
        }
    }
    let mut app = app();
    let e = width_node(&mut app, 0.0);
    app.add_systems(Update, drop_ended);
    spring_to(TweenProperty::Width, px(10.0), SPRING)(app.world_mut().entity_mut(e));
    updates(&mut app, 300);
    assert!(app.world().get_entity(e).is_err());
}
