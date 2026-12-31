// SPDX-License-Identifier: MPL-2.0
//! Spring channels of a [`UiTween`]: motion that keeps its velocity when it gets a new target
//! (ADR-16721).
//!
//! A [`SpringTween`] drives one property with a [`Spring`] in place of a duration and an easing curve. It
//! runs beside the tween's [`TweenPlan`]; [`crate::tween::advance_tweens`] feeds both the game clock. When a
//! property has both, the spring writes it.
//!
//! - [`spring_to`] is the usual way in: it starts a spring, or gives the motion in flight a new target at
//!   its current value and velocity. That holds for a spring and for a fixed-duration tween alike.
//! - [`spring_show`] and [`spring_hide`] are the same for appearing and disappearing, so a hide can turn
//!   into a show halfway.
//!
//! ```no_run
//! # use regia_app::prelude::*;
//! # use regia_ui::{Spring, TweenProperty, TweenValue, spring_to};
//! # fn open(mut commands: Commands, drawer: Single<Entity>) {
//! commands
//!     .entity(*drawer)
//!     .queue(spring_to(TweenProperty::TranslateX, TweenValue::Number(240.0), Spring::DEFAULT));
//! # }
//! ```
//!
//! Under reduced motion a spring jumps to its target.

use regia_app::prelude::*;

use crate::color::UiColor;
use crate::spring::Spring;
use crate::tween::{Reveal, TweenPlan, TweenProperty, TweenValue, UiTween};

/// One property driven by a spring. A number uses the first lane, a colour all four.
#[derive(Debug, Clone, PartialEq)]
pub struct SpringTween {
    property: TweenProperty,
    to: TweenValue,
    spring: Spring,
    /// Start value; `None` until the spring starts, unless [`Self::from`] gave one.
    from: Option<TweenValue>,
    /// Velocity at the start, in units per second.
    velocity: [f32; 4],
    /// Seconds since the start.
    age: f32,
    /// Seconds from the start to rest.
    settle: f32,
    started: bool,
}

fn lanes(v: TweenValue) -> [f32; 4] {
    match v {
        TweenValue::Number(n) => [n, 0.0, 0.0, 0.0],
        TweenValue::Color(c) => c.0,
    }
}

impl SpringTween {
    /// A spring from the property's current value, at rest, to `to`.
    pub fn to(property: TweenProperty, to: TweenValue, spring: Spring) -> Self {
        Self {
            property,
            to,
            spring,
            from: None,
            velocity: [0.0; 4],
            age: 0.0,
            settle: 0.0,
            started: false,
        }
    }

    /// Sets the start value.
    #[must_use]
    pub fn from(mut self, from: TweenValue) -> Self {
        self.from = Some(from);
        self
    }

    /// Sets the start velocity of a number, in units per second (a flick, a drag that let go).
    #[must_use]
    pub fn with_velocity(mut self, velocity: f32) -> Self {
        self.velocity = [velocity, 0.0, 0.0, 0.0];
        self
    }

    /// What the spring animates.
    pub fn property(&self) -> TweenProperty {
        self.property
    }

    /// Where it comes to rest.
    pub fn target(&self) -> TweenValue {
        self.to
    }

    /// The spring's constants.
    pub fn constants(&self) -> Spring {
        self.spring
    }

    /// Whether it reached its target and stopped.
    pub fn at_rest(&self) -> bool {
        self.started && self.age >= self.settle
    }

    /// The value now; `None` before the first frame of a spring without a start value.
    pub fn value(&self) -> Option<TweenValue> {
        if self.at_rest() {
            return Some(self.to);
        }
        let from = self.from?;
        Some(match self.to {
            _ if !self.started => from,
            TweenValue::Number(_) => TweenValue::Number(self.state().0[0]),
            TweenValue::Color(_) => TweenValue::Color(UiColor(self.state().0)),
        })
    }

    /// The velocity now, in units per second and of the target's kind (for a colour, per channel).
    pub fn velocity(&self) -> TweenValue {
        let v = if self.started {
            self.state().1
        } else {
            self.velocity
        };
        match self.to {
            TweenValue::Number(_) => TweenValue::Number(v[0]),
            TweenValue::Color(_) => TweenValue::Color(UiColor(v)),
        }
    }

    /// Value and velocity of every lane now.
    fn state(&self) -> ([f32; 4], [f32; 4]) {
        let to = lanes(self.to);
        if self.at_rest() {
            return (to, [0.0; 4]);
        }
        let from = self.from.map_or(to, lanes);
        let mut out = ([0.0; 4], [0.0; 4]);
        for i in 0..4 {
            let s = self.spring.sample(from[i], to[i], self.velocity[i], self.age);
            out.0[i] = s.value;
            out.1[i] = s.velocity;
        }
        out
    }

    /// Starts from `value` at `velocity`, unless an explicit start value was given.
    fn start(&mut self, value: TweenValue, velocity: [f32; 4]) {
        if self.from.is_none() {
            self.from = Some(value);
            // A velocity the caller gave replaces the one the property had.
            if self.velocity == [0.0; 4] {
                self.velocity = velocity;
            }
        }
        self.restart();
    }

    /// Time zero of a motion whose start value and velocity are set.
    fn restart(&mut self) {
        self.age = 0.0;
        self.started = true;
        let from = self.from.unwrap_or(self.to);
        let same_kind = matches!(from, TweenValue::Color(_)) == matches!(self.to, TweenValue::Color(_));
        self.settle = if same_kind {
            let (from, to) = (lanes(from), lanes(self.to));
            (0..4)
                .map(|i| self.spring.settle_time(from[i], to[i], self.velocity[i]))
                .fold(0.0, f32::max)
        } else {
            0.0
        };
    }

    /// New target and constants; value and velocity carry over.
    fn retarget(&mut self, to: TweenValue, spring: Spring) {
        if self.started {
            let (value, velocity) = self.state();
            self.from = Some(match self.to {
                TweenValue::Number(_) => TweenValue::Number(value[0]),
                TweenValue::Color(_) => TweenValue::Color(UiColor(value)),
            });
            self.velocity = velocity;
        }
        self.to = to;
        self.spring = spring;
        if self.started {
            self.restart();
        }
    }

    /// Seconds until rest.
    pub(crate) fn remaining(&self) -> f32 {
        (self.settle - self.age).max(0.0)
    }

    /// Moves the clock on by `dt` seconds, or to the end.
    pub(crate) fn advance(&mut self, dt: f32, jump: bool) {
        self.age = if jump {
            self.settle
        } else {
            (self.age + dt).min(self.settle)
        };
    }

    /// What to write now. An overshoot past what the property can hold is cut off: a size or a colour
    /// channel below zero, an alpha above one. ([`crate::Opacity`] is clamped where it is written.)
    pub(crate) fn output(&self) -> TweenValue {
        match self.value().unwrap_or(self.to) {
            TweenValue::Number(v)
                if matches!(self.property, TweenProperty::Width | TweenProperty::Height) =>
            {
                TweenValue::Number(v.max(0.0))
            }
            TweenValue::Color(UiColor([r, g, b, a])) if !self.at_rest() => {
                TweenValue::Color(UiColor([r.max(0.0), g.max(0.0), b.max(0.0), a.clamp(0.0, 1.0)]))
            }
            v => v,
        }
    }
}

impl UiTween {
    /// A tween with one spring and no fixed-duration plan.
    pub fn spring(spring: SpringTween) -> Self {
        Self::new(TweenPlan::Parallel(Vec::new())).with_spring(spring)
    }

    /// The same tween with `spring` beside its plan. A spring on the same property is replaced.
    #[must_use]
    pub fn with_spring(mut self, spring: SpringTween) -> Self {
        self.put_spring(spring);
        self
    }

    /// Springs `property` to `to` from where it is: when this tween animates it already, by a spring or by
    /// the plan, the motion goes on from the current value at the current velocity. Other properties, and
    /// what happens at the end ([`Self::hide_on_finish`]), stay as they are.
    pub fn retarget(&mut self, property: TweenProperty, to: TweenValue, spring: Spring) {
        self.done = false;
        match self.springs.iter_mut().find(|s| s.property == property) {
            Some(running) => running.retarget(to, spring),
            None => self.put_spring(SpringTween::to(property, to, spring)),
        }
    }

    /// The springs, in the order they were added.
    pub fn springs(&self) -> &[SpringTween] {
        &self.springs
    }

    /// Every property the tween animates, by its plan or by a spring (each once).
    pub fn properties(&self) -> Vec<TweenProperty> {
        let mut out = self.plan.properties();
        for s in &self.springs {
            if !out.contains(&s.property) {
                out.push(s.property);
            }
        }
        out
    }

    /// Adds a spring for the next [`Self::start_springs`], in place of one on the same property.
    pub(crate) fn put_spring(&mut self, spring: SpringTween) {
        self.done = false;
        self.starting = true;
        match self.springs.iter_mut().find(|s| s.property == spring.property) {
            Some(slot) => *slot = spring,
            None => self.springs.push(spring),
        }
    }

    /// Starts the springs added since the last frame. One on a property the running plan animates takes
    /// the plan's value and velocity, the others the `current` value at rest. A plan with nothing left to
    /// write is dropped, so it does not hold the tween open.
    pub(crate) fn start_springs(&mut self, current: &dyn Fn(TweenProperty) -> TweenValue) {
        let plan_ran = self.bound;
        for s in self.springs.iter_mut().filter(|s| !s.started) {
            let (value, velocity) = plan_ran
                .then(|| self.plan.motion_at(s.property, self.elapsed))
                .flatten()
                .unwrap_or_else(|| (current(s.property), [0.0; 4]));
            s.start(value, velocity);
        }
        let superseded = |p: &TweenProperty| self.springs.iter().any(|s| s.property == *p);
        if self.events.is_empty() && !self.springs.is_empty() && self.plan.properties().iter().all(superseded)
        {
            self.plan = TweenPlan::Parallel(Vec::new());
        }
    }

    /// Turns the tween into a show or a hide. What is in flight turns round where it is.
    fn spring_reveal(&mut self, how: Reveal, spring: Spring, show: bool) {
        let animated = self.properties();
        let offset = match how {
            Reveal::Fade => [0.0; 2],
            Reveal::Slide(offset) => offset,
        };
        let slides = matches!(how, Reveal::Slide(_));
        // Property, value when hidden, value when shown, whether this reveal moves it by itself.
        let ends = [
            (TweenProperty::Opacity, 0.0, 1.0, true),
            (TweenProperty::TranslateX, offset[0], 0.0, slides),
            (TweenProperty::TranslateY, offset[1], 0.0, slides),
        ];
        for (property, hidden, shown, moves) in ends {
            let to = TweenValue::Number(if show { shown } else { hidden });
            if animated.contains(&property) {
                // A fade also ends a slide that was in flight, at the rest position.
                self.retarget(property, to, spring);
            } else if moves {
                let new = SpringTween::to(property, to, spring);
                self.put_spring(if show {
                    new.from(TweenValue::Number(hidden))
                } else {
                    new
                });
            }
        }
        self.show_on_start = show;
        self.hide_on_finish = !show;
        self.starting = true;
    }
}

/// Runs `change` on the entity's tween, or on an empty one that it then starts.
fn change_tween(mut entity: EntityWorldMut, change: impl FnOnce(&mut UiTween)) {
    if let Some(mut running) = entity.get_mut::<UiTween>() {
        change(&mut running);
    } else {
        let mut tween = UiTween::new(TweenPlan::Parallel(Vec::new()));
        change(&mut tween);
        entity.insert(tween);
    }
}

/// Entity command: springs `property` to `to`, keeping the value and velocity of a motion in flight
/// ([`UiTween::retarget`]). Call it as often as the target moves. On a node that is being hidden it leaves
/// the hide in place; [`spring_show`] turns that round.
pub fn spring_to(
    property: TweenProperty,
    to: TweenValue,
    spring: Spring,
) -> impl FnOnce(EntityWorldMut) + Send + 'static {
    move |entity: EntityWorldMut| change_tween(entity, |t| t.retarget(property, to, spring))
}

/// Entity command: fades or slides the node in on a spring, out of `Display::None` first. A hide in flight
/// turns round where it is; otherwise it starts from the hidden end, like [`UiTween::show`].
pub fn spring_show(how: Reveal, spring: Spring) -> impl FnOnce(EntityWorldMut) + Send + 'static {
    move |entity: EntityWorldMut| change_tween(entity, |t| t.spring_reveal(how, spring, true))
}

/// Entity command: fades or slides the node out on a spring and sets `Display::None` at rest. It starts
/// from the current values, and a show in flight turns round where it is.
pub fn spring_hide(how: Reveal, spring: Spring) -> impl FnOnce(EntityWorldMut) + Send + 'static {
    move |entity: EntityWorldMut| change_tween(entity, |t| t.spring_reveal(how, spring, false))
}
