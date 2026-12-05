// Regia patch (ADR-11245, ADR-11760): original event-order adapter for gilrs 0.11.2.
// Copyright 2026 Regia contributors. MIT OR Apache-2.0, as the surrounding crate.

use gilrs_core::{Event, EventType};

/// Announces an unseen backend pad before draining its held input, and keeps polling past dropped
/// unknown-id events so a drop is never indistinguishable from an empty queue.
/// Both blocking and nonblocking callers drain the held input before polling.
pub(super) fn next_raw_event<S>(
    pending: &mut Option<Event>,
    known: usize,
    source: &mut S,
    mut poll: impl FnMut(&mut S) -> Option<Event>,
    mut backend_has: impl FnMut(&S, usize) -> bool,
) -> Option<Event> {
    loop {
        let raw = pending.take().or_else(|| poll(source))?;
        if matches!(raw.event, EventType::Connected | EventType::Disconnected) || raw.id < known {
            return Some(raw);
        }
        if raw.id == known && backend_has(source, raw.id) {
            *pending = Some(raw);
            let mut connected = Event::new(raw.id, EventType::Connected);
            connected.time = raw.time;
            return Some(connected);
        }
        error!(
            "Platform implementation error: input event for unknown gamepad id {} (known: {}), dropped",
            raw.id, known
        );
    }
}

/// [`next_raw_event`], remembering the pads it announced itself (`synthesized`): the backend's own
/// late `Connected` for such a pad is dropped, since the pad is already connected and replacing
/// its data would lose the held-button state and announce it twice. A `Disconnected` ends the
/// record, so a later `Connected` for that id is a new pad.
pub(super) fn next_raw_event_once<S>(
    pending: &mut Option<Event>,
    synthesized: &mut Vec<usize>,
    known: usize,
    source: &mut S,
    mut poll: impl FnMut(&mut S) -> Option<Event>,
    mut backend_has: impl FnMut(&S, usize) -> bool,
) -> Option<Event> {
    loop {
        let event = next_raw_event(pending, known, source, &mut poll, &mut backend_has)?;
        match event.event {
            EventType::Connected if pending.as_ref().is_some_and(|held| held.id == event.id) => {
                synthesized.push(event.id);
            }
            EventType::Connected | EventType::Disconnected => {
                if let Some(at) = synthesized.iter().position(|id| *id == event.id) {
                    synthesized.swap_remove(at);
                    if event.event == EventType::Connected {
                        continue;
                    }
                }
            }
            _ => {}
        }
        return Some(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gilrs_core::native_ev_codes::{AXIS_LSTICKX, BTN_SOUTH};
    use std::collections::VecDeque;
    use std::time::{Duration, UNIX_EPOCH};

    fn input(id: usize, event: EventType) -> Event {
        let mut raw = Event::new(id, event);
        raw.time = UNIX_EPOCH + Duration::from_secs(123);
        raw
    }

    #[test]
    fn unannounced_pad_connects_before_each_kind_of_input_and_keeps_time() {
        for event in [
            EventType::ButtonPressed(BTN_SOUTH),
            EventType::ButtonReleased(BTN_SOUTH),
            EventType::AxisValueChanged(1234, AXIS_LSTICKX),
        ] {
            let raw = input(1, event);
            let mut pending = None;
            let mut one = Some(raw);
            let connected =
                next_raw_event(&mut pending, 1, &mut one, Option::take, |_, id| id == 1).unwrap();
            assert_eq!(connected.id, raw.id);
            assert_eq!(connected.event, EventType::Connected);
            assert_eq!(connected.time, raw.time);
            assert_eq!(pending, Some(raw));
            // Production handles Connected and creates the second metadata entry before this call.
            let mut empty = ();
            let delivered = next_raw_event(
                &mut pending,
                2,
                &mut empty,
                |_| panic!("must drain the held event before polling (including blocking polls)"),
                |_, _| panic!("known pads need no backend lookup"),
            );
            assert_eq!(delivered, Some(raw));
            assert!(pending.is_none());
        }
    }

    #[test]
    fn a_late_backend_connected_for_an_announced_pad_is_dropped() {
        let press = input(1, EventType::ButtonPressed(BTN_SOUTH));
        let late = input(1, EventType::Connected);
        let gone = input(1, EventType::Disconnected);
        let again = input(1, EventType::Connected);
        let mut queue = VecDeque::from([press, late, gone, again]);
        let (mut pending, mut synthesized) = (None, Vec::new());
        let mut known = 1;
        let mut seen = Vec::new();
        while let Some(ev) = next_raw_event_once(
            &mut pending,
            &mut synthesized,
            known,
            &mut queue,
            VecDeque::pop_front,
            |_, id| id == 1,
        ) {
            if ev.event == EventType::Connected && ev.id == known {
                known += 1;
            }
            seen.push(ev.event);
        }
        assert_eq!(
            seen,
            vec![
                EventType::Connected,
                press.event,
                EventType::Disconnected,
                EventType::Connected
            ],
            "the announced pad connects once; after a disconnect the id is a new pad"
        );
        assert!(synthesized.is_empty());
    }

    #[test]
    fn unannounced_pad_known_input_and_lifecycle_events_are_unchanged() {
        for raw in [
            input(0, EventType::ButtonPressed(BTN_SOUTH)),
            input(1, EventType::Connected),
            input(0, EventType::Disconnected),
        ] {
            let mut pending = None;
            let mut one = Some(raw);
            assert_eq!(
                next_raw_event(
                    &mut pending,
                    1,
                    &mut one,
                    Option::take,
                    |_, _| panic!("no lookup")
                ),
                Some(raw)
            );
            assert!(pending.is_none());
        }
    }

    #[test]
    fn unannounced_pad_missing_or_nonsequential_backend_ids_are_dropped() {
        for (id, exists) in [(1, false), (2, true), (usize::MAX, true)] {
            let mut pending = None;
            let mut one = Some(input(id, EventType::ButtonPressed(BTN_SOUTH)));
            assert_eq!(
                next_raw_event(&mut pending, 1, &mut one, Option::take, |_, _| exists),
                None
            );
            assert!(one.is_none());
            assert!(pending.is_none());
        }
        let mut empty = ();
        assert!(next_raw_event(
            &mut None,
            1,
            &mut empty,
            |_| None,
            |_, _| panic!("no event")
        )
        .is_none());
    }

    #[test]
    fn unannounced_pad_dropped_event_keeps_draining_subsequent_good_events() {
        let bad = input(2, EventType::ButtonPressed(BTN_SOUTH));
        let good = input(0, EventType::ButtonPressed(BTN_SOUTH));
        let mut queue = VecDeque::from([bad, good]);
        let mut pending = None;
        let mut drained = Vec::new();
        while let Some(ev) =
            next_raw_event(&mut pending, 1, &mut queue, VecDeque::pop_front, |_, _| {
                false
            })
        {
            drained.push(ev);
        }
        assert_eq!(
            drained,
            vec![good],
            "a dropped bad id must not stall the drain before subsequent good events"
        );
        assert!(queue.is_empty());
        assert!(pending.is_none());

        // Multiple consecutive bad ids followed by an unannounced valid pad: drop all bad ids and
        // still synthesize Connected + hold its input in the same drain.
        let unannounced = input(1, EventType::AxisValueChanged(512, AXIS_LSTICKX));
        let mut queue = VecDeque::from([
            input(4, EventType::ButtonPressed(BTN_SOUTH)),
            input(9, EventType::ButtonReleased(BTN_SOUTH)),
            unannounced,
        ]);
        let connected = next_raw_event(
            &mut pending,
            1,
            &mut queue,
            VecDeque::pop_front,
            |_, id| id == 1,
        )
        .expect("unannounced valid pad must surface after dropped bad ids");
        assert_eq!(connected.id, 1);
        assert_eq!(connected.event, EventType::Connected);
        assert_eq!(connected.time, unannounced.time);
        assert_eq!(pending, Some(unannounced));
        assert!(queue.is_empty());
    }
}
