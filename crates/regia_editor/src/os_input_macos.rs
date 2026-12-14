// SPDX-License-Identifier: MPL-2.0
//! The AppKit half of the native macOS menu bar (ADR-10152): builds `NSMenu`s from
//! [`crate::os_input::native_menus`] and replaces winit's default menu, whose Quit item called
//! `terminate:` and so quit without the editor's unsaved-changes prompt.
//!
//! Every editor item targets one `RegiaEditorMenuTarget` object whose action pushes the item's path
//! (by its tag) onto a queue the shell drains each frame ([`take_clicks`]) and wakes the event loop.
//! Hide, Hide Others and Show All use AppKit's own actions. Only the app menu's items have key
//! equivalents, so the editor's other shortcuts stay with egui and never run twice. The logic (which
//! menus, which items, what a click runs) is target-independent and tested on Linux; this file is
//! compiled and tested on the Mac only (ADR-8821 item 6).
#![allow(unsafe_code)] // Objective-C class definition and AppKit calls (docs/04-conventions.md § 5); see each SAFETY note

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObject, NSObjectProtocol, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSEventModifierFlags, NSMenu, NSMenuItem};
use objc2_foundation::NSString;

use crate::command_palette::KeyChord;
use crate::os_input::NativeMenu;

/// Wakes the editor's event loop after a click (the idle loop runs at 1 Hz).
type Wake = Arc<dyn Fn() + Send + Sync>;

/// `NSApplicationTerminateReply::TerminateCancel` (0): cancels AppKit's immediate `terminate:` so
/// the editor's close-request / unsaved-changes prompt decides whether to exit (ADR-13682).
const NS_TERMINATE_CANCEL: usize = 0;

static CLICKS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static WAKE: Mutex<Option<Wake>> = Mutex::new(None);
static ENABLED: Mutex<Vec<bool>> = Mutex::new(Vec::new());

thread_local! {
    /// The path of each item, by tag. AppKit calls the target on the main thread only.
    static PATHS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; the class adds no ivars and no Drop, and is
    // main-thread only like every AppKit menu object.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RegiaEditorMenuTarget"]
    struct MenuTarget;

    // SAFETY: NSObjectProtocol has no requirements beyond being an NSObject subclass.
    unsafe impl NSObjectProtocol for MenuTarget {}

    impl MenuTarget {
        // SAFETY: an action method: one object argument (the sender, an NSMenuItem: the only senders
        // are the items built below), no return value.
        #[unsafe(method(regiaMenuClicked:))]
        fn clicked(&self, sender: &NSMenuItem) {
            on_click(sender.tag());
        }

        // SAFETY: AppKit `NSMenuItemValidation` informal protocol (`- (BOOL)validateMenuItem:`),
        // called on the main thread before showing a menu to enable or grey out each item.
        #[unsafe(method(validateMenuItem:))]
        fn validate_menu_item(&self, item: &NSMenuItem) -> bool {
            is_enabled(item.tag())
        }
    }
);

impl MenuTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's designated initializer on a freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }
}

fn queue_path(path: String) {
    CLICKS.lock().unwrap_or_else(PoisonError::into_inner).push(path);
    let wake = WAKE.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(wake) = wake {
        wake();
    }
}

fn on_click(tag: isize) {
    let path = PATHS.with(|paths| {
        usize::try_from(tag)
            .ok()
            .and_then(|i| paths.borrow().get(i).cloned())
    });
    if let Some(path) = path {
        queue_path(path);
    }
}

/// Updates the per-tag enabled flags read by `validateMenuItem:` (ADR-13682).
pub(crate) fn set_enabled(flags: &[bool]) {
    let mut guard = ENABLED.lock().unwrap_or_else(PoisonError::into_inner);
    guard.clear();
    guard.extend_from_slice(flags);
}

fn is_enabled(tag: isize) -> bool {
    let Ok(index) = usize::try_from(tag) else {
        return true;
    };
    let guard = ENABLED.lock().unwrap_or_else(PoisonError::into_inner);
    guard.get(index).copied().unwrap_or(true)
}

/// Objective-C callback for `-[WinitApplicationDelegate applicationShouldTerminate:]`: routes Dock
/// Quit and logout `terminate:` into the editor's close-request / unsaved-changes prompt instead
/// of terminating immediately (ADR-13682).
///
/// # Safety
/// Registered as the Objective-C implementation of `applicationShouldTerminate:` on the
/// application delegate class and invoked only by AppKit on the main thread; the arguments are
/// ignored and only mutex-guarded Rust state is touched.
unsafe extern "C-unwind" fn application_should_terminate(
    _this: *mut AnyObject,
    _cmd: Sel,
    _sender: *mut AnyObject,
) -> usize {
    queue_path("app:quit".to_owned());
    NS_TERMINATE_CANCEL
}

/// Adds `applicationShouldTerminate:` to winit's existing `NSApplicationDelegate` class without
/// replacing the delegate instance (winit asserts `delegate.is_kind_of::<ApplicationDelegate>()`
/// on every event). Re-assigns the delegate while holding a strong reference so AppKit refreshes
/// its cached selector flags.
fn install_terminate_hook(app: &NSApplication) -> bool {
    let Some(delegate) = app.delegate() else {
        return false;
    };
    let obj: &AnyObject = (*delegate).as_ref();
    let cls: *const AnyClass = obj.class();
    // SAFETY: `application_should_terminate` matches Objective-C's
    // `- (NSApplicationTerminateReply)applicationShouldTerminate:(NSApplication *)sender`
    // (`NSUInteger` = `usize` on 64-bit macOS, encoding `"Q@:@"`). `class_addMethod` is a safe
    // no-op returning `false` when the class already implements that selector.
    let imp: Imp = unsafe {
        std::mem::transmute::<unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject) -> usize, Imp>(
            application_should_terminate,
        )
    };
    // SAFETY: `cls` is the valid Objective-C class of `app.delegate()`; `imp` and `"Q@:@"` match
    // `applicationShouldTerminate:`.
    let added = unsafe {
        objc2::ffi::class_addMethod(
            cls.cast_mut(),
            sel!(applicationShouldTerminate:),
            imp,
            c"Q@:@".as_ptr(),
        )
        .as_bool()
    };
    if added {
        // Refresh AppKit's cached delegate selector flags while keeping `delegate` strongly alive.
        app.setDelegate(None);
        app.setDelegate(Some(&delegate));
    }
    added
}

/// Takes the clicked paths since the last call.
pub(crate) fn take_clicks() -> Vec<String> {
    std::mem::take(&mut *CLICKS.lock().unwrap_or_else(PoisonError::into_inner))
}

/// The key equivalent of a table chord (`Ctrl+Alt+H` → `h` with Command and Option).
fn key_equivalent(chord: &str) -> Option<(String, NSEventModifierFlags)> {
    let chord = KeyChord::parse(chord)?;
    let key = match chord.key {
        egui::Key::Comma => ",".to_owned(),
        key => key.name().to_lowercase(),
    };
    let mut mask = NSEventModifierFlags::empty();
    if chord.command {
        mask |= NSEventModifierFlags::Command;
    }
    if chord.alt {
        mask |= NSEventModifierFlags::Option;
    }
    if chord.shift {
        mask |= NSEventModifierFlags::Shift;
    }
    Some((key, mask))
}

fn item(
    mtm: MainThreadMarker,
    title: &str,
    action: Sel,
    key: Option<&str>,
    target: Option<&AnyObject>,
    tag: isize,
) -> Retained<NSMenuItem> {
    let (key_text, mask) = key.and_then(key_equivalent).unzip();
    let key_text = NSString::from_str(key_text.as_deref().unwrap_or(""));
    // SAFETY: `action` is a selector the target (or, with no target, NSApplication through the
    // responder chain) implements with the action signature: `regiaMenuClicked:` above, or AppKit's
    // `hide:`, `hideOtherApplications:` and `unhideAllApplications:`.
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(action),
            &key_text,
        )
    };
    if let Some(mask) = mask {
        item.setKeyEquivalentModifierMask(mask);
    }
    item.setTag(tag);
    // SAFETY: the target is the leaked `MenuTarget` (alive for the rest of the process), which
    // implements `action`; `None` sends the action up the responder chain to NSApplication.
    unsafe { item.setTarget(target) };
    item
}

/// Builds the menu bar from `menus` and makes it the application's main menu, replacing winit's
/// default menu. `wake` is called after each click. Returns `false` off the main thread.
pub(crate) fn install(menus: &[NativeMenu], wake: Option<Wake>) -> bool {
    let Some(mtm) = MainThreadMarker::new() else {
        return false;
    };
    *WAKE.lock().unwrap_or_else(PoisonError::into_inner) = wake;
    let target = MenuTarget::new(mtm);
    let target_object: &AnyObject = &target;
    let bar = NSMenu::new(mtm);
    let mut paths = Vec::new();
    for menu in menus {
        let top = NSMenuItem::new(mtm);
        let title = NSString::from_str(&menu.title);
        let list = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
        top.setTitle(&title);
        // One submenu level for `Shape/Cuboid`-style titles, created at the first item using it.
        let mut submenus: BTreeMap<String, Retained<NSMenu>> = BTreeMap::new();
        for entry in &menu.items {
            if entry.separator_before {
                list.addItem(&NSMenuItem::separatorItem(mtm));
            }
            let (action, item_target) = match entry.path.as_str() {
                "app:hide" => (sel!(hide:), None),
                "app:hide_others" => (sel!(hideOtherApplications:), None),
                "app:show_all" => (sel!(unhideAllApplications:), None),
                _ => (sel!(regiaMenuClicked:), Some(target_object)),
            };
            let tag = isize::try_from(paths.len()).unwrap_or(isize::MAX);
            paths.push(entry.path.clone());
            let (parent, leaf_title) = match entry.title.split_once('/') {
                Some((group, rest)) => (Some(group), rest),
                None => (None, entry.title.as_str()),
            };
            let leaf = item(mtm, leaf_title, action, entry.key, item_target, tag);
            match parent {
                None => list.addItem(&leaf),
                Some(group) => {
                    let sub = submenus.entry(group.to_owned()).or_insert_with(|| {
                        let group_title = NSString::from_str(group);
                        let sub = NSMenu::initWithTitle(NSMenu::alloc(mtm), &group_title);
                        let holder = NSMenuItem::new(mtm);
                        holder.setTitle(&group_title);
                        holder.setSubmenu(Some(&sub));
                        list.addItem(&holder);
                        sub
                    });
                    sub.addItem(&leaf);
                }
            }
        }
        top.setSubmenu(Some(&list));
        bar.addItem(&top);
    }
    PATHS.with(|cell| *cell.borrow_mut() = paths);
    let app = NSApplication::sharedApplication(mtm);
    app.setMainMenu(Some(&bar));
    let _ = install_terminate_hook(&app);
    // A menu item does not retain its target: the target lives for the rest of the process.
    std::mem::forget(target);
    true
}
