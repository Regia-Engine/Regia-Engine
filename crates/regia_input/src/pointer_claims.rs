// SPDX-License-Identifier: MPL-2.0
//! Mouse buttons the runtime UI has claimed (`docs/specs/18-runtime-ui.md` § 4 "Input routing",
//! ADR-7976).
//!
//! A mouse press that lands on a UI widget belongs to the UI from its press to its release: the
//! action evaluation reads a claimed button as up for every binding that names it, so neither the
//! press nor the release edge reaches gameplay. `regia_ui` writes the claims in `PreUpdate`
//! before [`crate::InputSet::Evaluation`]; this crate only honors them. With no UI installed the
//! set stays empty and nothing changes.

use regia_app::prelude::*;
use regia_core::math::Vec2;
use regia_platform::{MouseButton, TouchPhase};

use crate::device::Mouse;
use crate::touch::{GestureEvent, TouchPoint, Touches};

/// The mouse buttons whose current press belongs to the UI (ADR-7976).
///
/// The latch is press-to-release: a button is claimed on its press edge when the pointer is over a
/// hit-testable UI node, and it stays claimed until that button is up again, so a drag that leaves
/// the widget stays the UI's. A press that started on the world stays the game's when the pointer
/// later moves over UI. Claims are derived state: recordings and replays never store them.
///
/// # Example
///
/// ```
/// use regia_input::{Mouse, PointerClaims};
/// use regia_platform::MouseButton;
///
/// let mut claims = PointerClaims::default();
/// assert!(claims.enabled());
/// claims.claim(MouseButton::Left);
/// assert!(claims.is_claimed(MouseButton::Left));
/// // Nothing is held on this mouse, so the next tracking pass releases the claim.
/// claims.track(&Mouse::default(), false);
/// assert!(claims.claimed().is_empty());
/// ```
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct PointerClaims {
    /// Claimed buttons, in claim order, no duplicates.
    claimed: Vec<MouseButton>,
    /// Whether claims are written and honored.
    enabled: bool,
    /// Presses claimed since start-up (agent reporting).
    presses: u64,
    /// Finger ids whose current touch belongs to the UI, in claim order (ADR-10680).
    touches: Vec<u64>,
    /// Finger ids already decided (claimed or left to the game) while they are tracked.
    touches_seen: Vec<u64>,
    /// This frame's wheel motion belongs to the UI (ADR-10680).
    wheel: bool,
}

impl Default for PointerClaims {
    fn default() -> Self {
        Self {
            claimed: Vec::new(),
            enabled: true,
            presses: 0,
            touches: Vec::new(),
            touches_seen: Vec::new(),
            wheel: false,
        }
    }
}

impl PointerClaims {
    /// The claimed buttons, in claim order. Empty while claims are disabled.
    pub fn claimed(&self) -> &[MouseButton] {
        if self.enabled { &self.claimed } else { &[] }
    }

    /// Whether `button`'s current press belongs to the UI (always false while disabled).
    pub fn is_claimed(&self, button: MouseButton) -> bool {
        self.enabled && self.claimed.contains(&button)
    }

    /// Whether claims are written and honored (default true).
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Turns claims on or off. Off drops every current claim, so gameplay reads the mouse as it is
    /// (the behavior before ADR-7976). A button that was claimed when this turns off reads as held
    /// on the next evaluation, which gameplay sees as a fresh press.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.claimed.clear();
            self.touches.clear();
            self.touches_seen.clear();
            self.wheel = false;
        }
    }

    /// How many presses the UI has claimed since start-up.
    pub fn claimed_presses(&self) -> u64 {
        self.presses
    }

    /// Claims `button` until its release (see [`PointerClaims::track`]). Returns whether it was not
    /// already claimed. Does nothing while disabled.
    pub fn claim(&mut self, button: MouseButton) -> bool {
        if !self.enabled || self.claimed.contains(&button) {
            return false;
        }
        self.claimed.push(button);
        self.presses += 1;
        true
    }

    /// Drops the claim on `button`; returns whether it was claimed.
    pub fn release(&mut self, button: MouseButton) -> bool {
        let before = self.claimed.len();
        self.claimed.retain(|b| *b != button);
        self.claimed.len() != before
    }

    /// Whether any mouse button's press edge is this frame (the only frames a claim can start on).
    pub fn has_press_edge(mouse: &Mouse) -> bool {
        !mouse.just_pressed.is_empty()
    }

    /// One frame of the press-to-release latch, from this frame's mouse state: every claimed button
    /// that is no longer held, or was released this frame, is released; then every button whose
    /// press edge is this frame is claimed when `over_ui` (the pointer is over a hit-testable UI
    /// node). A press and release in one frame's batch (still down for that frame, see
    /// [`crate::InputSource::raw`]) is claimed for that frame and released on the next; a release
    /// and a new press in one batch is a new press, claimed only over UI.
    pub fn track(&mut self, mouse: &Mouse, over_ui: bool) {
        self.claimed
            .retain(|b| mouse.pressed(*b) && !mouse.just_released(*b));
        if !over_ui || !self.enabled {
            return;
        }
        let mut pressed: Vec<MouseButton> = mouse.just_pressed.iter().copied().collect();
        // A hash set has no stable order; claim order is reported to agents.
        pressed.sort_by_key(|b| button_order(*b));
        for button in pressed {
            self.claim(button);
        }
    }

    /// The finger ids whose current touch belongs to the UI, in claim order (ADR-10680). Empty
    /// while claims are disabled.
    pub fn claimed_touches(&self) -> &[u64] {
        if self.enabled { &self.touches } else { &[] }
    }

    /// Whether finger `id`'s current touch belongs to the UI (always false while disabled).
    pub fn is_touch_claimed(&self, id: u64) -> bool {
        self.enabled && self.touches.contains(&id)
    }

    /// Claims finger `id` until it is no longer tracked (see [`PointerClaims::track_touches`]).
    /// Returns whether it was not already claimed. Does nothing while disabled.
    pub fn claim_touch(&mut self, id: u64) -> bool {
        if !self.enabled || self.touches.contains(&id) {
            return false;
        }
        self.touches.push(id);
        if !self.touches_seen.contains(&id) {
            self.touches_seen.push(id);
        }
        self.presses += 1;
        true
    }

    /// One frame of the touch latch (ADR-10680): a claimed or decided finger that [`Touches`] no
    /// longer tracks is forgotten (a finger stays tracked through the frame it lifts, so its tap or
    /// swipe is still matched to it); every finger seen for the first time is claimed when
    /// `over_ui(start)` says it landed on a hit-testable UI node, and is otherwise the game's for
    /// the whole touch. A finger that lands on the world stays the game's when it slides over UI.
    pub fn track_touches(&mut self, touches: &Touches, mut over_ui: impl FnMut(Vec2) -> bool) {
        self.touches.retain(|id| touches.get(*id).is_some());
        self.touches_seen.retain(|id| touches.get(*id).is_some());
        if !self.enabled {
            return;
        }
        let fresh: Vec<TouchPoint> = touches
            .iter()
            .filter(|p| !self.touches_seen.contains(&p.id))
            .copied()
            .collect();
        for point in fresh {
            self.touches_seen.push(point.id);
            let live = !matches!(point.phase, TouchPhase::Cancelled);
            if live && over_ui(point.start) {
                self.claim_touch(point.id);
            }
        }
    }

    /// Whether `gesture` came from a finger the UI claimed (ADR-10680): a tap, double tap or long
    /// press at a claimed finger's position, a swipe with a claimed finger's start and end, or a
    /// pinch or two-finger pan while a claimed finger is down. Gesture bindings skip these.
    pub fn claims_gesture(&self, gesture: &GestureEvent, touches: &Touches) -> bool {
        if self.claimed_touches().is_empty() {
            return false;
        }
        let mut claimed = touches.iter().filter(|p| self.is_touch_claimed(p.id));
        match *gesture {
            GestureEvent::Tap { position }
            | GestureEvent::DoubleTap { position }
            | GestureEvent::LongPress { position } => claimed.any(|p| p.current == position),
            GestureEvent::Swipe { start, end, .. } => claimed.any(|p| p.start == start && p.current == end),
            GestureEvent::Pinch { .. } | GestureEvent::TwoFingerPan { .. } => claimed.next().is_some(),
        }
    }

    /// Whether this frame's wheel motion belongs to the UI (always false while disabled).
    pub fn wheel_claimed(&self) -> bool {
        self.enabled && self.wheel
    }

    /// Gives this frame's wheel motion to the UI or to the game (ADR-10680). `regia_ui` sets it
    /// every frame the wheel moves: claimed while the pointer is over a hit-testable UI node or a
    /// UI press lasts. Does nothing while disabled.
    pub fn set_wheel_claimed(&mut self, claimed: bool) {
        self.wheel = self.enabled && claimed;
    }

    /// Whether the game reads anything other than the device for `mouse` this frame: a claimed
    /// button (its press, release, and the pointer motion while it is held: a UI drag) or the
    /// claimed wheel.
    pub fn masks_mouse(&self) -> bool {
        !self.claimed().is_empty() || self.wheel_claimed()
    }

    /// `mouse` as the game reads it, or `None` when nothing is claimed (ADR-7976, ADR-10680):
    /// every claimed button up (no held bit, no edge), the motion zero while a claimed button is
    /// held (a slider or list drag does not also turn the camera), and the wheel zero while the UI
    /// has it. The wheel notches of a claimed frame never pulse: they are dropped from the queue
    /// before the evaluation. The action evaluation reads this copy instead of the device.
    pub(crate) fn masked(&self, mouse: &Mouse) -> Option<Mouse> {
        if !self.masks_mouse() {
            return None;
        }
        let mut masked = mouse.clone();
        for button in self.claimed() {
            masked.held.remove(button);
            masked.just_pressed.remove(button);
            masked.just_released.remove(button);
        }
        if !self.claimed().is_empty() {
            masked.delta = Vec2::ZERO;
        }
        if self.wheel_claimed() {
            masked.wheel = Vec2::ZERO;
            masked.wheel_step = Vec2::ZERO;
        }
        Some(masked)
    }
}

/// The mouse as gameplay should read it (ADR-10680): the device with the UI's claims applied, for
/// systems that read [`Mouse`] directly instead of through actions. A claimed button reads up
/// (no press or release edge), the motion is zero while a claimed button is held, and the wheel is
/// zero while the UI has it; the position is the device's. With no [`PointerClaims`] (no UI) it
/// reads the device unchanged.
///
/// ```
/// use regia_input::{GameMouse, Mouse, PointerClaims};
/// use regia_platform::MouseButton;
///
/// let mouse = Mouse::default();
/// let mut claims = PointerClaims::default();
/// claims.claim(MouseButton::Left);
/// let game = GameMouse::new(&mouse, Some(&claims));
/// assert!(!game.pressed(MouseButton::Left));
/// ```
#[derive(Debug, Clone, Copy)]
pub struct GameMouse<'a> {
    mouse: &'a Mouse,
    claims: Option<&'a PointerClaims>,
}

impl<'a> GameMouse<'a> {
    /// The game's view of `mouse` under `claims` (pass `claims.as_deref()` of an
    /// `Option<Res<PointerClaims>>`).
    #[must_use]
    pub fn new(mouse: &'a Mouse, claims: Option<&'a PointerClaims>) -> Self {
        Self { mouse, claims }
    }

    fn claimed(&self, button: MouseButton) -> bool {
        self.claims.is_some_and(|c| c.is_claimed(button))
    }

    fn dragging(&self) -> bool {
        self.claims.is_some_and(|c| !c.claimed().is_empty())
    }

    /// True while `button` is held and its press is not the UI's.
    pub fn pressed(&self, button: MouseButton) -> bool {
        !self.claimed(button) && self.mouse.pressed(button)
    }

    /// True on the frame `button` went down, unless the UI claimed the press.
    pub fn just_pressed(&self, button: MouseButton) -> bool {
        !self.claimed(button) && self.mouse.just_pressed(button)
    }

    /// True on the frame `button` came back up, unless the press was the UI's.
    pub fn just_released(&self, button: MouseButton) -> bool {
        !self.claimed(button) && self.mouse.just_released(button)
    }

    /// The cursor position (never masked: hover is not a claim).
    pub fn position(&self) -> Vec2 {
        self.mouse.position()
    }

    /// This frame's motion, zero while a UI press lasts.
    pub fn delta(&self) -> Vec2 {
        if self.dragging() {
            Vec2::ZERO
        } else {
            self.mouse.delta()
        }
    }

    /// This frame's wheel motion, zero while the UI has the wheel.
    pub fn wheel(&self) -> Vec2 {
        if self.claims.is_some_and(PointerClaims::wheel_claimed) {
            Vec2::ZERO
        } else {
            self.mouse.wheel()
        }
    }

    /// The device itself, claims not applied.
    pub fn device(&self) -> &'a Mouse {
        self.mouse
    }
}

/// The touches gameplay should read (ADR-10680): [`Touches`] without the fingers the UI claimed.
///
/// ```
/// use regia_input::{GameTouches, PointerClaims, Touches};
///
/// let touches = Touches::default();
/// let claims = PointerClaims::default();
/// assert_eq!(GameTouches::new(&touches, Some(&claims)).iter().count(), 0);
/// ```
#[derive(Debug, Clone, Copy)]
pub struct GameTouches<'a> {
    touches: &'a Touches,
    claims: Option<&'a PointerClaims>,
}

impl<'a> GameTouches<'a> {
    /// The game's view of `touches` under `claims`.
    #[must_use]
    pub fn new(touches: &'a Touches, claims: Option<&'a PointerClaims>) -> Self {
        Self { touches, claims }
    }

    fn mine(&self, id: u64) -> bool {
        !self.claims.is_some_and(|c| c.is_touch_claimed(id))
    }

    /// The touch with finger id `id`, unless the UI claimed it.
    pub fn get(&self, id: u64) -> Option<&'a TouchPoint> {
        self.touches.get(id).filter(|p| self.mine(p.id))
    }

    /// The tracked touches the UI did not claim.
    pub fn iter(&self) -> impl Iterator<Item = &'a TouchPoint> + 'a {
        let claims = self.claims;
        self.touches
            .iter()
            .filter(move |p| !claims.is_some_and(|c| c.is_touch_claimed(p.id)))
    }

    /// Whether `gesture` is the game's (not from a finger the UI claimed).
    pub fn gesture_is_mine(&self, gesture: &GestureEvent) -> bool {
        !self
            .claims
            .is_some_and(|c| c.claims_gesture(gesture, self.touches))
    }

    /// The device state itself, claims not applied.
    pub fn device(&self) -> &'a Touches {
        self.touches
    }
}

/// A stable sort key for mouse buttons (left, right, middle, back, forward, other by code).
fn button_order(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
        MouseButton::Other(code) => 5 + u32::from(code),
    }
}

/// The lower-case name agents see for a mouse button (`left`, `right`, `middle`, `back`,
/// `forward`, `other_<code>`).
pub fn mouse_button_name(button: MouseButton) -> String {
    match button {
        MouseButton::Left => "left".to_owned(),
        MouseButton::Right => "right".to_owned(),
        MouseButton::Middle => "middle".to_owned(),
        MouseButton::Back => "back".to_owned(),
        MouseButton::Forward => "forward".to_owned(),
        MouseButton::Other(code) => format!("other_{code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(held: &[MouseButton], just: &[MouseButton]) -> Mouse {
        let mut mouse = Mouse::default();
        mouse.held.extend(held.iter().copied());
        mouse.just_pressed.extend(just.iter().copied());
        mouse
    }

    #[test]
    fn a_press_over_ui_is_claimed_until_its_release() {
        let mut claims = PointerClaims::default();
        claims.track(&mouse(&[MouseButton::Left], &[MouseButton::Left]), true);
        assert_eq!(claims.claimed(), &[MouseButton::Left]);
        // Held, pointer now off the UI: still claimed.
        claims.track(&mouse(&[MouseButton::Left], &[]), false);
        assert!(claims.is_claimed(MouseButton::Left));
        claims.track(&mouse(&[], &[]), false);
        assert!(claims.claimed().is_empty());
        assert_eq!(claims.claimed_presses(), 1);
    }

    #[test]
    fn a_held_world_press_is_never_claimed_over_ui() {
        let mut claims = PointerClaims::default();
        claims.track(&mouse(&[MouseButton::Left], &[MouseButton::Left]), false);
        claims.track(&mouse(&[MouseButton::Left], &[]), true);
        assert!(claims.claimed().is_empty());
    }

    #[test]
    fn a_batched_click_is_claimed_for_its_frame() {
        let mut claims = PointerClaims::default();
        // Pressed and released in one batch: an edge without the held bit.
        claims.track(&mouse(&[], &[MouseButton::Right]), true);
        assert!(claims.is_claimed(MouseButton::Right));
        let masked = claims.masked(&mouse(&[], &[MouseButton::Right]));
        assert_eq!(masked.map(|m| m.just_pressed(MouseButton::Right)), Some(false));
        claims.track(&mouse(&[], &[]), true);
        assert!(claims.claimed().is_empty());
    }

    #[test]
    fn a_release_and_new_press_in_one_batch_is_a_new_press() {
        let mut claims = PointerClaims::default();
        claims.track(&mouse(&[MouseButton::Left], &[MouseButton::Left]), true);
        let mut again = mouse(&[MouseButton::Left], &[MouseButton::Left]);
        again.just_released.insert(MouseButton::Left);
        claims.track(&again, false);
        assert!(claims.claimed().is_empty(), "the new press started off the UI");
    }

    #[test]
    fn disabled_claims_neither_claim_nor_mask() {
        let mut claims = PointerClaims::default();
        claims.claim(MouseButton::Left);
        claims.set_enabled(false);
        assert!(claims.claimed().is_empty());
        claims.track(&mouse(&[MouseButton::Left], &[MouseButton::Left]), true);
        assert!(!claims.is_claimed(MouseButton::Left));
        assert!(claims.masked(&mouse(&[MouseButton::Left], &[])).is_none());
    }

    #[test]
    fn claim_order_is_stable() {
        let mut claims = PointerClaims::default();
        claims.track(
            &mouse(
                &[MouseButton::Middle, MouseButton::Left, MouseButton::Right],
                &[MouseButton::Middle, MouseButton::Left, MouseButton::Right],
            ),
            true,
        );
        assert_eq!(
            claims.claimed(),
            &[MouseButton::Left, MouseButton::Right, MouseButton::Middle]
        );
        assert_eq!(mouse_button_name(MouseButton::Other(7)), "other_7");
    }
}
