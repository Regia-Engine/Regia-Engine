//! The view that has the keyboard: `UIKeyInput` for plain typing, `UITextInput` for input methods
//! that compose (Chinese, Japanese, Korean, dictation).
//!
//! It is an empty subview of the drawing view, so it takes no touches and shares its coordinates.
//! Its document is the marked text only ([`MarkedText`]): the application owns the committed text.

use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Range;

use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{declare_class, msg_send, msg_send_id, mutability, ClassType, DeclaredClass};
use objc2_foundation::{
    CGPoint, CGRect, CGSize, MainThreadMarker, NSArray, NSAttributedStringKey, NSComparisonResult,
    NSDictionary, NSInteger, NSObject, NSRange, NSString,
};
use objc2_ui_kit::{
    NSWritingDirection, UIKeyInput, UIResponder, UITextAutocapitalizationType,
    UITextAutocorrectionType, UITextInput, UITextInputDelegate, UITextInputStringTokenizer,
    UITextInputTokenizer, UITextInputTraits, UITextLayoutDirection, UITextPosition, UITextRange,
    UITextSelectionRect, UITextSmartDashesType, UITextSmartInsertDeleteType, UITextSmartQuotesType,
    UITextSpellCheckingType, UITextStorageDirection, UIView,
};

use super::app_state::{self, EventWrapper};
use super::marked_text::{MarkedText, TextAction};
use super::window::WinitUIWindow;
use crate::event::{ElementState, Event, Ime, KeyEvent, WindowEvent};
use crate::keyboard::{Key, KeyCode, KeyLocation, NamedKey, NativeKeyCode, PhysicalKey};
use crate::platform_impl::platform::DEVICE_ID;
use crate::platform_impl::KeyEventExtra;
use crate::window::WindowId as RootWindowId;

declare_class!(
    /// A UTF-16 offset into the marked text.
    struct TextPosition;

    unsafe impl ClassType for TextPosition {
        #[inherits(NSObject)]
        type Super = UITextPosition;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextPosition";
    }

    impl DeclaredClass for TextPosition {
        type Ivars = usize;
    }
);

impl TextPosition {
    fn new(mtm: MainThreadMarker, offset: usize) -> Retained<UITextPosition> {
        let this = mtm.alloc().set_ivars(offset);
        let this: Retained<Self> = unsafe { msg_send_id![super(this), init] };
        Retained::into_super(this)
    }

    /// UIKit passes back only positions it got from the view. Any other object counts as the start.
    fn offset(position: &UITextPosition) -> usize {
        if !position.is_kind_of::<Self>() {
            return 0;
        }
        // SAFETY: The class was checked above.
        let position = unsafe { &*(position as *const UITextPosition).cast::<Self>() };
        *position.ivars()
    }
}

declare_class!(
    /// A UTF-16 range of the marked text.
    struct TextRange;

    unsafe impl ClassType for TextRange {
        #[inherits(NSObject)]
        type Super = UITextRange;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextRange";
    }

    impl DeclaredClass for TextRange {
        type Ivars = Range<usize>;
    }

    unsafe impl TextRange {
        #[method(isEmpty)]
        fn is_empty(&self) -> bool {
            self.ivars().is_empty()
        }

        #[method_id(start)]
        fn start(&self) -> Retained<UITextPosition> {
            TextPosition::new(MainThreadMarker::from(self), self.ivars().start)
        }

        #[method_id(end)]
        fn end(&self) -> Retained<UITextPosition> {
            TextPosition::new(MainThreadMarker::from(self), self.ivars().end)
        }
    }
);

impl TextRange {
    fn new(mtm: MainThreadMarker, range: Range<usize>) -> Retained<UITextRange> {
        let this = mtm.alloc().set_ivars(range);
        let this: Retained<Self> = unsafe { msg_send_id![super(this), init] };
        Retained::into_super(this)
    }

    fn offsets(range: &UITextRange) -> Range<usize> {
        if !range.is_kind_of::<Self>() {
            return 0..0;
        }
        // SAFETY: The class was checked above.
        let range = unsafe { &*(range as *const UITextRange).cast::<Self>() };
        range.ivars().clone()
    }
}

pub(crate) struct TextInputState {
    marked: RefCell<MarkedText>,
    /// Where the application draws the text cursor, in the view's points.
    cursor_area: Cell<CGRect>,
    /// A `UITextInputDelegate`, which UIKit owns.
    delegate: RefCell<Option<Weak<AnyObject>>>,
    marked_style: RefCell<Option<Retained<NSDictionary<NSAttributedStringKey, AnyObject>>>>,
    tokenizer: OnceCell<Retained<UITextInputStringTokenizer>>,
}

declare_class!(
    pub(crate) struct TextInputView;

    unsafe impl ClassType for TextInputView {
        #[inherits(UIResponder, NSObject)]
        type Super = UIView;
        type Mutability = mutability::MainThreadOnly;
        const NAME: &'static str = "WinitTextInputView";
    }

    impl DeclaredClass for TextInputView {
        type Ivars = TextInputState;
    }

    unsafe impl TextInputView {
        #[method(canBecomeFirstResponder)]
        fn can_become_first_responder(&self) -> bool {
            true
        }

        #[method(resignFirstResponder)]
        fn resign_first_responder(&self) -> bool {
            let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
            if resigned {
                self.edit(MarkedText::end_session);
            }
            resigned
        }
    }

    unsafe impl NSObjectProtocol for TextInputView {}

    // The application gets each character as it is typed and could not take back a correction.
    unsafe impl UITextInputTraits for TextInputView {
        #[method(autocapitalizationType)]
        fn autocapitalization_type(&self) -> UITextAutocapitalizationType {
            UITextAutocapitalizationType::None
        }

        #[method(autocorrectionType)]
        fn autocorrection_type(&self) -> UITextAutocorrectionType {
            UITextAutocorrectionType::No
        }

        #[method(spellCheckingType)]
        fn spell_checking_type(&self) -> UITextSpellCheckingType {
            UITextSpellCheckingType::No
        }

        #[method(smartQuotesType)]
        fn smart_quotes_type(&self) -> UITextSmartQuotesType {
            UITextSmartQuotesType::No
        }

        #[method(smartDashesType)]
        fn smart_dashes_type(&self) -> UITextSmartDashesType {
            UITextSmartDashesType::No
        }

        #[method(smartInsertDeleteType)]
        fn smart_insert_delete_type(&self) -> UITextSmartInsertDeleteType {
            UITextSmartInsertDeleteType::No
        }
    }

    unsafe impl UIKeyInput for TextInputView {
        // The application's text is not visible here, so the delete key always stays enabled.
        #[method(hasText)]
        fn has_text(&self) -> bool {
            true
        }

        #[method(insertText:)]
        fn insert_text(&self, text: &NSString) {
            let text = text.to_string();
            self.edit(|marked| marked.insert(&text));
        }

        #[method(deleteBackward)]
        fn delete_backward(&self) {
            self.edit(MarkedText::delete_backward);
        }
    }

    unsafe impl UITextInput for TextInputView {
        #[method_id(textInRange:)]
        fn text_in_range(&self, range: &UITextRange) -> Option<Retained<NSString>> {
            let marked = self.ivars().marked.borrow();
            Some(NSString::from_str(marked.text_in(TextRange::offsets(range))))
        }

        #[method(replaceRange:withText:)]
        fn replace_range(&self, range: &UITextRange, text: &NSString) {
            let text = text.to_string();
            self.edit(|marked| marked.replace(TextRange::offsets(range), &text));
        }

        #[method_id(selectedTextRange)]
        fn selected_text_range(&self) -> Option<Retained<UITextRange>> {
            let selection = self.ivars().marked.borrow().selection_utf16();
            Some(TextRange::new(MainThreadMarker::from(self), selection))
        }

        #[method(setSelectedTextRange:)]
        fn set_selected_text_range(&self, range: Option<&UITextRange>) {
            if let Some(range) = range {
                self.edit(|marked| marked.select(TextRange::offsets(range)));
            }
        }

        #[method_id(markedTextRange)]
        fn marked_text_range(&self) -> Option<Retained<UITextRange>> {
            let marked = self.ivars().marked.borrow();
            marked
                .is_marked()
                .then(|| TextRange::new(MainThreadMarker::from(self), 0..marked.len_utf16()))
        }

        #[method_id(markedTextStyle)]
        fn marked_text_style(
            &self,
        ) -> Option<Retained<NSDictionary<NSAttributedStringKey, AnyObject>>> {
            self.ivars().marked_style.borrow().clone()
        }

        #[method(setMarkedTextStyle:)]
        fn set_marked_text_style(
            &self,
            style: Option<&NSDictionary<NSAttributedStringKey, AnyObject>>,
        ) {
            // SAFETY: The pointer comes from a live reference.
            let style = style
                .and_then(|style| unsafe { Retained::retain((style as *const NSDictionary<_, _>).cast_mut()) });
            self.ivars().marked_style.replace(style);
        }

        #[method(setMarkedText:selectedRange:)]
        fn set_marked_text(&self, text: Option<&NSString>, selected: NSRange) {
            let text = text.map(|text| text.to_string()).unwrap_or_default();
            let end = selected.location.saturating_add(selected.length);
            self.edit(|marked| marked.set_marked(&text, selected.location..end));
        }

        #[method(unmarkText)]
        fn unmark_text(&self) {
            self.edit(MarkedText::unmark);
        }

        #[method_id(beginningOfDocument)]
        fn beginning_of_document(&self) -> Retained<UITextPosition> {
            TextPosition::new(MainThreadMarker::from(self), 0)
        }

        #[method_id(endOfDocument)]
        fn end_of_document(&self) -> Retained<UITextPosition> {
            TextPosition::new(MainThreadMarker::from(self), self.len())
        }

        #[method_id(textRangeFromPosition:toPosition:)]
        fn text_range(
            &self,
            from: &UITextPosition,
            to: &UITextPosition,
        ) -> Option<Retained<UITextRange>> {
            let (from, to) = (TextPosition::offset(from), TextPosition::offset(to));
            Some(TextRange::new(MainThreadMarker::from(self), from.min(to)..from.max(to)))
        }

        #[method_id(positionFromPosition:offset:)]
        fn position_from(
            &self,
            position: &UITextPosition,
            offset: NSInteger,
        ) -> Option<Retained<UITextPosition>> {
            self.moved(position, offset)
        }

        #[method_id(positionFromPosition:inDirection:offset:)]
        fn position_in_direction(
            &self,
            position: &UITextPosition,
            direction: UITextLayoutDirection,
            offset: NSInteger,
        ) -> Option<Retained<UITextPosition>> {
            // `?` does not work here: the macro changes the method's return type.
            let offset = if goes_back(direction) { offset.checked_neg() } else { Some(offset) };
            offset.and_then(|offset| self.moved(position, offset))
        }

        #[method(comparePosition:toPosition:)]
        fn compare_position(
            &self,
            position: &UITextPosition,
            other: &UITextPosition,
        ) -> NSComparisonResult {
            TextPosition::offset(position).cmp(&TextPosition::offset(other)).into()
        }

        #[method(offsetFromPosition:toPosition:)]
        fn offset_from(&self, from: &UITextPosition, to: &UITextPosition) -> NSInteger {
            TextPosition::offset(to) as NSInteger - TextPosition::offset(from) as NSInteger
        }

        #[method_id(inputDelegate)]
        fn input_delegate(&self) -> Option<Retained<ProtocolObject<dyn UITextInputDelegate>>> {
            self.delegate()
        }

        #[method(setInputDelegate:)]
        fn set_input_delegate(&self, delegate: Option<&ProtocolObject<dyn UITextInputDelegate>>) {
            // SAFETY: The pointer comes from a live reference to an object.
            let delegate = delegate.and_then(|delegate| unsafe {
                Retained::retain((delegate as *const ProtocolObject<_>).cast::<AnyObject>().cast_mut())
            });
            self.ivars().delegate.replace(delegate.as_ref().map(Weak::from_retained));
        }

        #[method_id(tokenizer)]
        fn tokenizer(&self) -> Retained<ProtocolObject<dyn UITextInputTokenizer>> {
            let mtm = MainThreadMarker::from(self);
            let tokenizer = self.ivars().tokenizer.get_or_init(|| unsafe {
                UITextInputStringTokenizer::initWithTextInput(mtm.alloc(), self)
            });
            ProtocolObject::from_retained(tokenizer.clone())
        }

        #[method_id(positionWithinRange:farthestInDirection:)]
        fn farthest_position(
            &self,
            range: &UITextRange,
            direction: UITextLayoutDirection,
        ) -> Option<Retained<UITextPosition>> {
            let range = TextRange::offsets(range);
            let offset = if goes_back(direction) { range.start } else { range.end };
            Some(TextPosition::new(MainThreadMarker::from(self), offset))
        }

        #[method_id(characterRangeByExtendingPosition:inDirection:)]
        fn extended_range(
            &self,
            position: &UITextPosition,
            direction: UITextLayoutDirection,
        ) -> Option<Retained<UITextRange>> {
            let offset = TextPosition::offset(position);
            let range =
                if goes_back(direction) { 0..offset } else { offset..self.len().max(offset) };
            Some(TextRange::new(MainThreadMarker::from(self), range))
        }

        #[method(baseWritingDirectionForPosition:inDirection:)]
        fn writing_direction(
            &self,
            _position: &UITextPosition,
            _direction: UITextStorageDirection,
        ) -> NSWritingDirection {
            NSWritingDirection::Natural
        }

        #[method(setBaseWritingDirection:forRange:)]
        fn set_writing_direction(&self, _direction: NSWritingDirection, _range: &UITextRange) {}

        // The application lays the marked text out and reports one rectangle for all of it.
        #[method(firstRectForRange:)]
        fn first_rect(&self, _range: &UITextRange) -> CGRect {
            self.ivars().cursor_area.get()
        }

        #[method(caretRectForPosition:)]
        fn caret_rect(&self, _position: &UITextPosition) -> CGRect {
            self.ivars().cursor_area.get()
        }

        #[method_id(selectionRectsForRange:)]
        fn selection_rects(&self, _range: &UITextRange) -> Retained<NSArray<UITextSelectionRect>> {
            NSArray::new()
        }

        #[method_id(closestPositionToPoint:)]
        fn closest_position(&self, _point: CGPoint) -> Option<Retained<UITextPosition>> {
            Some(TextPosition::new(MainThreadMarker::from(self), self.len()))
        }

        #[method_id(closestPositionToPoint:withinRange:)]
        fn closest_position_in_range(
            &self,
            _point: CGPoint,
            range: &UITextRange,
        ) -> Option<Retained<UITextPosition>> {
            let end = TextRange::offsets(range).end;
            Some(TextPosition::new(MainThreadMarker::from(self), end))
        }

        #[method_id(characterRangeAtPoint:)]
        fn character_range_at_point(&self, _point: CGPoint) -> Option<Retained<UITextRange>> {
            None
        }
    }
);

/// Text runs left to right here: the application does the layout.
fn goes_back(direction: UITextLayoutDirection) -> bool {
    direction == UITextLayoutDirection::Left || direction == UITextLayoutDirection::Up
}

impl TextInputView {
    pub(crate) fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = mtm.alloc().set_ivars(TextInputState {
            marked: RefCell::default(),
            cursor_area: Cell::new(CGRect::ZERO),
            delegate: RefCell::new(None),
            marked_style: RefCell::new(None),
            tokenizer: OnceCell::new(),
        });
        unsafe { msg_send_id![super(this), initWithFrame: CGRect::ZERO] }
    }

    /// Shows or hides the keyboard: it is up while this view is the first responder.
    pub(crate) fn set_active(&self, active: bool) {
        let _: bool = unsafe {
            if active {
                self.becomeFirstResponder()
            } else {
                self.resignFirstResponder()
            }
        };
    }

    pub(crate) fn set_cursor_area(&self, origin: CGPoint, size: CGSize) {
        self.ivars().cursor_area.set(CGRect::new(origin, size));
    }

    /// Drops the marked text for the application. UIKit learns of a change it did not make through
    /// the input delegate, and then drops the composition too.
    pub(crate) fn reset(&self) {
        if !self.ivars().marked.borrow().is_marked() {
            return;
        }
        let delegate = self.delegate();
        let this: &ProtocolObject<dyn UITextInput> = ProtocolObject::from_ref(self);
        if let Some(delegate) = &delegate {
            unsafe {
                delegate.textWillChange(Some(this));
                delegate.selectionWillChange(Some(this));
            }
        }
        self.edit(MarkedText::clear);
        if let Some(delegate) = &delegate {
            unsafe {
                delegate.selectionDidChange(Some(this));
                delegate.textDidChange(Some(this));
            }
        }
    }

    fn delegate(&self) -> Option<Retained<ProtocolObject<dyn UITextInputDelegate>>> {
        let delegate = self.ivars().delegate.borrow().as_ref().and_then(Weak::load)?;
        // SAFETY: Only `setInputDelegate:` stores an object here, and it takes this protocol.
        Some(unsafe { Retained::cast(delegate) })
    }

    fn len(&self) -> usize {
        self.ivars().marked.borrow().len_utf16()
    }

    fn moved(&self, from: &UITextPosition, offset: NSInteger) -> Option<Retained<UITextPosition>> {
        let offset = TextPosition::offset(from).checked_add_signed(offset)?;
        (offset <= self.len()).then(|| TextPosition::new(MainThreadMarker::from(self), offset))
    }

    /// Changes the marked text and reports the result. The borrow ends before the events go out:
    /// the application may call back into this view.
    fn edit(&self, change: impl FnOnce(&mut MarkedText) -> Vec<TextAction>) {
        let actions = change(&mut self.ivars().marked.borrow_mut());
        let Some(window) = self.window() else { return };
        // SAFETY: This view is only ever installed in a `WinitUIWindow`.
        let window: Retained<WinitUIWindow> = unsafe { Retained::cast(window) };
        let window_id = RootWindowId(window.id());
        app_state::handle_nonuser_events(
            MainThreadMarker::from(self),
            actions.into_iter().flat_map(window_events).map(|event| {
                EventWrapper::StaticEvent(Event::WindowEvent { window_id, event })
            }),
        );
    }
}

fn window_events(action: TextAction) -> Vec<WindowEvent> {
    match action {
        TextAction::Enabled => vec![WindowEvent::Ime(Ime::Enabled)],
        TextAction::Preedit(text, cursor) => vec![WindowEvent::Ime(Ime::Preedit(text, cursor))],
        TextAction::Commit(text) => vec![WindowEvent::Ime(Ime::Commit(text))],
        TextAction::Disabled => vec![WindowEvent::Ime(Ime::Disabled)],
        // One press and release for each character.
        TextAction::Type(text) => text
            .chars()
            .flat_map(|c| {
                let text = smol_str::SmolStr::from_iter([c]);
                let key = Key::Character(text.clone());
                let physical = PhysicalKey::Unidentified(NativeKeyCode::Unidentified);
                press_and_release(key, physical, Some(text))
            })
            .collect(),
        TextAction::Backspace => press_and_release(
            Key::Named(NamedKey::Backspace),
            PhysicalKey::Code(KeyCode::Backspace),
            None,
        )
        .into(),
    }
}

fn press_and_release(
    logical_key: Key,
    physical_key: PhysicalKey,
    text: Option<smol_str::SmolStr>,
) -> [WindowEvent; 2] {
    [ElementState::Pressed, ElementState::Released].map(|state| WindowEvent::KeyboardInput {
        device_id: DEVICE_ID,
        event: KeyEvent {
            state,
            logical_key: logical_key.clone(),
            physical_key,
            platform_specific: KeyEventExtra {},
            repeat: false,
            location: KeyLocation::Standard,
            text: text.clone().filter(|_| state == ElementState::Pressed),
        },
        is_synthetic: false,
    })
}
