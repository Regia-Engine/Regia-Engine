// SPDX-License-Identifier: MPL-2.0
//! The iOS life cycle and input seams that hold no UIKit type, run on every host: live
//! [`MobileScreen`] changes, marked text, the scene life cycle gate and the Bonjour advertisement.

#[path = "../../../../vendor/winit/src/platform_impl/ios/marked_text.rs"]
mod marked_text;
#[path = "../../../../vendor/winit/src/platform_impl/ios/scene_state.rs"]
mod scene_state;

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use marked_text::{MarkedText, TextAction};
use scene_state::{LifecycleEffect, LifecycleGate, LifecycleSignal, LifecycleSource};

use crate::bonjour::{
    AGENT_SERVICE, BONJOUR_INVALID, BONJOUR_REFUSED, Registrar, Registration, ServiceAdvert,
    ServiceAdvertiser, parse_txt,
};
use crate::mobile_screen::{MobileScreenSync, MobileScreenTarget};
use crate::{LifecycleEvent, MobileScreen, ScreenOrientation};

#[derive(Default)]
struct Calls(RefCell<Vec<String>>);

impl Calls {
    fn take(&self) -> Vec<String> {
        self.0.take()
    }
}

impl MobileScreenTarget for Calls {
    fn set_orientation(&self, orientation: ScreenOrientation) {
        self.0
            .borrow_mut()
            .push(format!("orientation {}", orientation.as_str()));
    }
    fn set_defer_edge_gestures(&self, defer: bool) {
        self.0.borrow_mut().push(format!("defer {defer}"));
    }
    fn set_home_indicator_hidden(&self, hidden: bool) {
        self.0.borrow_mut().push(format!("home {hidden}"));
    }
}

#[test]
fn kib_ios_lifecycle_platform_mobile_screen_change_reaches_an_open_window() {
    let mut sync = MobileScreenSync::default();
    let calls = Calls::default();
    let mut screen = MobileScreen::default();
    sync.opened(1, screen);
    screen.orientation = ScreenOrientation::Portrait;
    assert!(
        sync.sync(1, screen, &calls),
        "a changed orientation must be applied"
    );
    assert_eq!(calls.take(), ["orientation portrait"]);
    screen.defer_system_edge_gestures = false;
    screen.hide_home_indicator = false;
    assert!(sync.sync(1, screen, &calls));
    assert_eq!(calls.take(), ["defer false", "home false"]);
    assert_eq!(sync.applied(), Some(screen));
}

#[test]
fn kib_ios_lifecycle_platform_mobile_screen_applies_once_per_window() {
    let mut sync = MobileScreenSync::default();
    let calls = Calls::default();
    let screen = MobileScreen::default();
    let landscape = MobileScreen {
        orientation: ScreenOrientation::Landscape,
        ..screen
    };
    sync.opened(1, screen);
    sync.opened(2, screen);
    assert!(
        !sync.sync(1, screen, &calls),
        "the creation value is not applied again"
    );
    assert!(sync.sync(1, landscape, &calls));
    assert_eq!(sync.applied(), None, "the windows differ");
    assert!(sync.sync(2, landscape, &calls), "the second window needs it too");
    assert!(!sync.sync(1, landscape, &calls));
    assert!(!sync.sync(2, landscape, &calls));
    assert_eq!(calls.take(), ["orientation landscape", "orientation landscape"]);
    assert_eq!(sync.applied(), Some(landscape));
    sync.closed(1);
    sync.closed(2);
    assert_eq!(sync.applied(), None);
    // A window that was never announced gets every value.
    assert!(sync.sync(3, landscape, &calls));
    assert_eq!(calls.take(), ["orientation landscape", "defer true", "home true"]);
}

fn preedit(text: &str, at: usize) -> TextAction {
    TextAction::Preedit(text.into(), Some((at, at)))
}

fn cleared() -> TextAction {
    TextAction::Preedit(String::new(), None)
}

#[test]
fn kib_ios_lifecycle_platform_composition_reports_preedit_then_commit() {
    let mut marked = MarkedText::default();
    // Each kana is one UTF-16 unit and three bytes.
    assert_eq!(
        marked.set_marked("に", 1..1),
        [TextAction::Enabled, preedit("に", 3)]
    );
    assert_eq!(marked.set_marked("にほ", 2..2), [preedit("にほ", 6)]);
    assert!(marked.is_marked());
    assert_eq!((marked.len_utf16(), marked.selection_utf16()), (2, 2..2));
    assert_eq!(
        marked.insert("日本"),
        [cleared(), TextAction::Commit("日本".into())]
    );
    assert!(!marked.is_marked());
    assert_eq!(marked.unmark(), [], "nothing is left to accept");
    // The next composition does not announce itself again; the session's end does.
    assert_eq!(marked.set_marked("ご", 1..1), [preedit("ご", 3)]);
    assert_eq!(marked.unmark(), [cleared(), TextAction::Commit("ご".into())]);
    assert_eq!(marked.end_session(), [TextAction::Disabled]);
    assert_eq!(marked.end_session(), []);
}

#[test]
fn kib_ios_lifecycle_platform_composition_cancel_commits_nothing() {
    let mut marked = MarkedText::default();
    marked.set_marked("ni", 2..2);
    assert_eq!(marked.set_marked("", 0..0), [cleared()]);
    assert!(!marked.is_marked());
    marked.set_marked("ha", 2..2);
    assert_eq!(marked.delete_backward(), [preedit("h", 1)]);
    assert_eq!(marked.delete_backward(), [cleared()]);
    assert_eq!(marked.delete_backward(), [TextAction::Backspace]);
    // Losing the keyboard mid-composition drops it.
    marked.set_marked("ka", 2..2);
    assert_eq!(marked.end_session(), [cleared(), TextAction::Disabled]);
    assert!(!marked.is_marked());
}

#[test]
fn kib_ios_lifecycle_platform_plain_typing_stays_key_events() {
    let mut marked = MarkedText::default();
    assert_eq!(marked.insert("a"), [TextAction::Type("a".into())]);
    assert_eq!(marked.delete_backward(), [TextAction::Backspace]);
    assert_eq!(marked.end_session(), [], "no composition was announced");
}

#[test]
fn kib_ios_lifecycle_platform_composition_offsets_are_utf16_and_clamped() {
    let mut marked = MarkedText::default();
    // One supplementary-plane character: two UTF-16 units, four bytes.
    let text = "a\u{20BB7}b";
    assert_eq!(
        marked.set_marked(text, 1..3),
        [
            TextAction::Enabled,
            TextAction::Preedit(text.into(), Some((1, 5)))
        ]
    );
    assert_eq!(marked.len_utf16(), 4);
    assert_eq!(marked.text_in(1..3), "\u{20BB7}");
    assert_eq!(marked.text_in(0..99), text);
    assert_eq!(
        marked.select(2..99),
        [TextAction::Preedit(text.into(), Some((1, 6)))],
        "an offset inside a surrogate pair moves to the character's start"
    );
    #[allow(clippy::reversed_empty_ranges)]
    let reversed = marked.text_in(3..1);
    assert_eq!(reversed, "", "a reversed range is empty");
    assert_eq!(marked.replace(1..3, "x"), [preedit("axb", 2)]);
    assert_eq!(marked.text(), "axb");
}

#[test]
fn kib_ios_lifecycle_platform_scene_drives_the_life_cycle_once() {
    use LifecycleSignal::{BecameActive, DidEnterBackground, WillEnterForeground, WillResignActive};
    let mut gate = LifecycleGate::new(true);
    assert_eq!(gate.source(), LifecycleSource::Scene);
    let mut effects = Vec::new();
    // UIKit posts the application notification next to each scene callback.
    for signal in [
        WillEnterForeground,
        BecameActive,
        WillResignActive,
        DidEnterBackground,
        WillEnterForeground,
        BecameActive,
    ] {
        effects.extend(gate.signal(LifecycleSource::Scene, signal));
        effects.extend(gate.signal(LifecycleSource::Application, signal));
    }
    assert_eq!(
        effects,
        [
            LifecycleEffect::Resumed,
            LifecycleEffect::Suspended,
            LifecycleEffect::Occluded(true),
            LifecycleEffect::Occluded(false),
            LifecycleEffect::Resumed,
        ]
    );
}

#[test]
fn kib_ios_lifecycle_platform_scene_disconnect_suspends_an_active_app() {
    let mut gate = LifecycleGate::new(true);
    gate.signal(LifecycleSource::Scene, LifecycleSignal::BecameActive);
    assert_eq!(
        gate.scene_disconnected(),
        [LifecycleEffect::Suspended, LifecycleEffect::Occluded(true)]
    );
    assert_eq!(gate.scene_disconnected(), []);
    assert_eq!(
        gate.signal(LifecycleSource::Scene, LifecycleSignal::BecameActive),
        Some(LifecycleEffect::Resumed),
        "a reconnected scene resumes"
    );
}

#[test]
fn kib_ios_lifecycle_platform_without_a_scene_manifest_the_application_drives() {
    let mut gate = LifecycleGate::new(false);
    assert_eq!(gate.source(), LifecycleSource::Application);
    assert_eq!(
        gate.signal(LifecycleSource::Application, LifecycleSignal::BecameActive),
        Some(LifecycleEffect::Resumed)
    );
    assert_eq!(
        gate.signal(LifecycleSource::Scene, LifecycleSignal::WillResignActive),
        None
    );
    assert_eq!(gate.scene_disconnected(), []);
}

#[derive(Default)]
struct FakeDnsSd {
    live: Arc<AtomicUsize>,
    registered: Arc<AtomicUsize>,
    refuse: Arc<AtomicUsize>,
}

struct FakeRegistration(Arc<AtomicUsize>);

impl Registration for FakeRegistration {}

impl Drop for FakeRegistration {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Registrar for FakeDnsSd {
    fn register(&self, _advert: &ServiceAdvert) -> Result<Box<dyn Registration>, &'static str> {
        if self.refuse.load(Ordering::SeqCst) > 0 {
            return Err(BONJOUR_REFUSED);
        }
        self.live.fetch_add(1, Ordering::SeqCst);
        self.registered.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeRegistration(self.live.clone())))
    }
}

#[test]
fn kib_ios_lifecycle_platform_bonjour_agent_advert_carries_only_the_bundle_id() {
    let advert = ServiceAdvert::agent("com.example.game", 47812).expect("a valid advertisement");
    assert_eq!(advert.service, AGENT_SERVICE);
    assert_eq!((advert.name.as_str(), advert.port), ("com.example.game", 47812));
    let record = advert.txt_record().expect("a valid record");
    assert_eq!(record, b"\x13id=com.example.game");
    assert_eq!(
        parse_txt(&record),
        [("id".to_owned(), "com.example.game".to_owned())]
    );
}

#[test]
fn kib_ios_lifecycle_platform_bonjour_cuts_a_long_name_but_not_the_id() {
    // Byte 63 falls inside the last two-byte letter, which goes as a whole.
    let id = format!("com.example.{}é.game", "a".repeat(50));
    let advert = ServiceAdvert::agent(&id, 47812).expect("a valid advertisement");
    assert_eq!(advert.name, format!("com.example.{}", "a".repeat(50)));
    let record = advert.txt_record().expect("a valid record");
    assert_eq!(parse_txt(&record), [("id".to_owned(), id)]);
}

#[test]
fn kib_ios_lifecycle_platform_bonjour_refuses_an_invalid_advert() {
    let long = "a".repeat(256);
    for (id, port) in [("", 1), ("com.example.game", 0), (long.as_str(), 1)] {
        assert_eq!(ServiceAdvert::agent(id, port), Err(BONJOUR_INVALID));
    }
    let with = |key: &str, value: &str| ServiceAdvert {
        service: AGENT_SERVICE.into(),
        name: "n".into(),
        port: 1,
        txt: vec![(key.into(), value.into())],
    };
    for advert in [with("", "v"), with("a=b", "v"), with("k", &long)] {
        assert_eq!(advert.txt_record(), Err(BONJOUR_INVALID));
    }
    // A record cut off mid-entry keeps the entries before the cut.
    assert_eq!(parse_txt(b"\x03a=b\x09c="), [("a".to_owned(), "b".to_owned())]);
}

#[test]
fn kib_ios_lifecycle_platform_bonjour_follows_suspend_and_resume() {
    let fake = FakeDnsSd::default();
    let (live, registered, refuse) = (fake.live.clone(), fake.registered.clone(), fake.refuse.clone());
    let advert = ServiceAdvert {
        service: AGENT_SERVICE.into(),
        name: "game".into(),
        port: 47812,
        txt: vec![("id".into(), "com.example.game".into())],
    };
    let mut advertiser = ServiceAdvertiser::new(advert, Box::new(fake));
    let count = |n: &AtomicUsize| n.load(Ordering::SeqCst);
    assert_eq!((count(&live), count(&registered)), (1, 1), "advertised at once");
    // The first resume after launch finds the service registered.
    advertiser.on_lifecycle(LifecycleEvent::Resumed);
    assert_eq!((count(&live), count(&registered)), (1, 1));
    advertiser.on_lifecycle(LifecycleEvent::Suspended);
    assert!(!advertiser.advertised());
    assert_eq!(count(&live), 0, "withdrawn while suspended");
    refuse.store(1, Ordering::SeqCst);
    advertiser.on_lifecycle(LifecycleEvent::Resumed);
    assert_eq!(
        (advertiser.advertised(), advertiser.error()),
        (false, Some(BONJOUR_REFUSED))
    );
    refuse.store(0, Ordering::SeqCst);
    advertiser.on_lifecycle(LifecycleEvent::Suspended);
    advertiser.on_lifecycle(LifecycleEvent::Resumed);
    assert_eq!((advertiser.advertised(), advertiser.error()), (true, None));
    assert_eq!((count(&live), count(&registered)), (1, 2));
    drop(advertiser);
    assert_eq!(count(&live), 0, "withdrawn with its owner");
}
