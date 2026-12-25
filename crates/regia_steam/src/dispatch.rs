// SPDX-License-Identifier: MPL-2.0
//! One dispatcher for the Steam callbacks the engine handles (ADR-14183).
//!
//! `steamworks` 0.13 keeps one handler per callback type per client: a host's `register_callback`
//! for a type the engine also registers replaces the engine's handler, and dropping either handle
//! removes whichever is current (ADR-10123). The engine's lobby, overlay, join, achievement and
//! stats events would then stop for the rest of the process.
//!
//! The engine therefore reaches its handlers two ways, and exactly one of them fires per callback:
//!
//! - **Its own pump** ([`engine_pump`]) runs `Client::process_callbacks`, which hands every
//!   callback to the dispatcher whatever is registered for its type. The registered handlers still
//!   run first (the host's too), but the engine's skip themselves on this thread while the pump
//!   runs, so the dispatcher is the only delivery here.
//! - **A host's `run_callbacks`** outside the engine pump: there the dispatcher sees nothing, and
//!   the engine's registrations ([`registered`]) deliver, unless a host registration replaced them.
//!
//! The engine keeps its registrations so a host that runs the callbacks itself still feeds it. A
//! host registration for one of the engine's types no longer silences the engine: the engine pumps
//! every frame, and that pump delivers through the dispatcher.

use std::cell::Cell;
use std::sync::{Arc, Mutex, PoisonError, Weak};

thread_local! {
    /// Set on the thread running [`engine_pump`].
    #[cfg_attr(
        target_os = "android",
        expect(
            clippy::missing_const_for_thread_local,
            reason = "ADR-12692: Clippy #13422 misreads Android's const TLS expansion"
        )
    )]
    static IN_ENGINE_PUMP: Cell<bool> = const { Cell::new(false) };
}

/// Restores [`IN_ENGINE_PUMP`] when the pump returns or unwinds.
struct PumpFlag {
    previous: bool,
}

impl Drop for PumpFlag {
    fn drop(&mut self) {
        IN_ENGINE_PUMP.with(|flag| flag.set(self.previous));
    }
}

/// Whether this thread is inside [`engine_pump`].
pub(crate) fn in_engine_pump() -> bool {
    IN_ENGINE_PUMP.with(Cell::get)
}

/// Runs `pump` (one `process_callbacks` round) with the engine-pump flag set on this thread.
pub(crate) fn engine_pump<R>(pump: impl FnOnce() -> R) -> R {
    let _flag = PumpFlag {
        previous: IN_ENGINE_PUMP.with(|flag| flag.replace(true)),
    };
    pump()
}

/// An engine handler for the callbacks of one part of the engine (the backend, the lobbies). It
/// takes the callback by reference: the dispatcher hands one value to every sink.
pub(crate) type Sink<E> = Arc<dyn Fn(&E) + Send + Sync>;

/// The dispatcher's weak hold on a [`Sink`].
type WeakSink<E> = Weak<dyn Fn(&E) + Send + Sync>;

/// The live engine sinks the engine pump hands each callback to.
///
/// Sinks are held weakly: the part that made a sink keeps the [`Sink`], and dropping it (the
/// backend shutting down, a lobby backend replaced) removes it from the dispatch.
pub(crate) struct Dispatcher<E> {
    sinks: Mutex<Vec<WeakSink<E>>>,
}

impl<E> Dispatcher<E> {
    /// An empty dispatcher (`const` for the process-wide one).
    pub(crate) const fn new() -> Self {
        Self {
            sinks: Mutex::new(Vec::new()),
        }
    }

    /// Adds `sink`; it receives callbacks until its last [`Arc`] is dropped.
    pub(crate) fn join(&self, sink: &Sink<E>) {
        let mut sinks = self.sinks.lock().unwrap_or_else(PoisonError::into_inner);
        sinks.retain(|s| s.strong_count() > 0);
        sinks.push(Arc::downgrade(sink));
    }

    /// Hands `event` to every live sink. The list lock is released before a sink runs, so a sink
    /// may join another one.
    pub(crate) fn dispatch(&self, event: &E) {
        let live: Vec<Sink<E>> = {
            let mut sinks = self.sinks.lock().unwrap_or_else(PoisonError::into_inner);
            sinks.retain(|s| s.strong_count() > 0);
            sinks.iter().filter_map(Weak::upgrade).collect()
        };
        for sink in live {
            sink(event);
        }
    }
}

/// The handler the engine registers for one callback type: `wrap` turns the typed callback into
/// the dispatcher's event, and the sink runs only outside the engine pump (inside it the dispatcher
/// delivers the same callback). The registration holds the sink weakly, like the dispatcher.
pub(crate) fn registered<C, E>(sink: &Sink<E>, wrap: fn(C) -> E) -> impl FnMut(C) + Send + 'static
where
    C: 'static,
    E: 'static,
{
    let sink = Arc::downgrade(sink);
    move |callback: C| {
        if in_engine_pump() {
            return;
        }
        if let Some(sink) = sink.upgrade() {
            sink(&wrap(callback));
        }
    }
}

/// The process's dispatcher for the live Steamworks client (the Steam API is one client per
/// process).
#[cfg(all(feature = "steamworks", not(target_os = "android")))]
pub(crate) static LIVE: Dispatcher<steamworks::CallbackResult> = Dispatcher::new();

/// One engine pump round on the live client: every callback reaches the registered handlers and
/// then [`LIVE`].
#[cfg(all(feature = "steamworks", not(target_os = "android")))]
pub(crate) fn pump_live(client: &steamworks::Client) {
    engine_pump(|| client.process_callbacks(|result| LIVE.dispatch(&result)));
}

/// Registers the engine handler for callback type `C` on the live client (see [`registered`]).
#[cfg(all(feature = "steamworks", not(target_os = "android")))]
pub(crate) fn register_live<C>(
    client: &steamworks::Client,
    sink: &Sink<steamworks::CallbackResult>,
    wrap: fn(C) -> steamworks::CallbackResult,
) -> steamworks::CallbackHandle
where
    C: steamworks::Callback + Send + 'static,
{
    client.register_callback(registered(sink, wrap))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    /// A callback in the fake: its type id and a payload.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Event {
        kind: i32,
        value: u32,
    }

    /// The fake's `LobbyEnter_t` id.
    const LOBBY_ENTER: i32 = 504;

    type Handler = Box<dyn FnMut(Event) + Send>;

    /// A `steamworks`-style callback table: one handler per type, a later registration replaces
    /// the earlier one.
    #[derive(Default)]
    struct FakeClient {
        handlers: Mutex<HashMap<i32, Handler>>,
    }

    impl FakeClient {
        fn register(&self, kind: i32, f: impl FnMut(Event) + Send + 'static) {
            self.handlers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(kind, Box::new(f));
        }

        fn run_registered(&self, event: Event) {
            if let Some(f) = self
                .handlers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_mut(&event.kind)
            {
                f(event);
            }
        }

        /// `run_callbacks` with one pending callback.
        fn run_callbacks(&self, event: Event) {
            self.run_registered(event);
        }

        /// `process_callbacks` with one pending callback: the registered handler, then `handler`.
        fn process_callbacks(&self, event: Event, handler: impl FnOnce(Event)) {
            self.run_registered(event);
            handler(event);
        }
    }

    /// An engine part's sink that records what it hears.
    fn recording() -> (Sink<Event>, Arc<Mutex<Vec<u32>>>) {
        let heard: Arc<Mutex<Vec<u32>>> = Arc::default();
        let log = Arc::clone(&heard);
        let sink: Sink<Event> = Arc::new(move |event: &Event| {
            log.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(event.value);
        });
        (sink, heard)
    }

    fn heard(log: &Arc<Mutex<Vec<u32>>>) -> Vec<u32> {
        std::mem::take(&mut *log.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn lobby_enter(value: u32) -> Event {
        Event {
            kind: LOBBY_ENTER,
            value,
        }
    }

    /// Why the dispatcher exists: the engine's own registration (the design before ADR-14183) is
    /// replaced by a host's registration for the same type, and the engine pump's `run_callbacks`
    /// then never reaches the engine.
    #[test]
    fn a_host_registration_silences_a_registration_only_engine() {
        let client = FakeClient::default();
        let (sink, log) = recording();
        let engine = Arc::clone(&sink);
        client.register(LOBBY_ENTER, move |event| engine(&event));
        client.run_callbacks(lobby_enter(1));
        assert_eq!(heard(&log), vec![1]);
        client.register(LOBBY_ENTER, |_| {});
        client.run_callbacks(lobby_enter(2));
        assert!(
            heard(&log).is_empty(),
            "the fake must behave like steamworks: the host's registration replaced the engine's"
        );
    }

    /// ADR-14183: after a host registers the same type, the engine pump still delivers each
    /// callback to the engine, once, and the host's handler runs too.
    #[test]
    fn the_engine_pump_delivers_after_a_host_replaces_the_registration() {
        let client = FakeClient::default();
        let dispatcher = Dispatcher::new();
        let (sink, log) = recording();
        dispatcher.join(&sink);
        client.register(LOBBY_ENTER, registered(&sink, |event: Event| event));
        let host: Arc<Mutex<Vec<u32>>> = Arc::default();
        let host_log = Arc::clone(&host);
        client.register(LOBBY_ENTER, move |event| {
            host_log
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(event.value);
        });
        engine_pump(|| client.process_callbacks(lobby_enter(3), |event| dispatcher.dispatch(&event)));
        assert_eq!(heard(&log), vec![3], "the engine hears the callback once");
        assert_eq!(heard(&host), vec![3], "the host's handler still runs");
        assert!(!in_engine_pump(), "the pump flag is cleared on return");
    }

    /// With its registration intact, the engine hears each callback exactly once in its own pump
    /// (the registration skips itself there) and once in a host's `run_callbacks` (the dispatcher
    /// is not reached there).
    #[test]
    fn an_intact_registration_and_the_dispatcher_never_both_deliver() {
        let client = FakeClient::default();
        let dispatcher = Dispatcher::new();
        let (sink, log) = recording();
        dispatcher.join(&sink);
        client.register(LOBBY_ENTER, registered(&sink, |event: Event| event));
        engine_pump(|| client.process_callbacks(lobby_enter(4), |event| dispatcher.dispatch(&event)));
        assert_eq!(heard(&log), vec![4], "engine pump: the dispatcher only");
        client.run_callbacks(lobby_enter(5));
        assert_eq!(heard(&log), vec![5], "host pump: the registration only");
    }

    /// A dropped sink leaves the dispatch and its registration goes quiet; other sinks keep
    /// hearing every callback.
    #[test]
    fn a_dropped_sink_stops_hearing_and_the_others_keep_going() {
        let client = FakeClient::default();
        let dispatcher = Dispatcher::new();
        let (backend, backend_log) = recording();
        let (lobbies, lobbies_log) = recording();
        dispatcher.join(&backend);
        dispatcher.join(&lobbies);
        client.register(LOBBY_ENTER, registered(&lobbies, |event: Event| event));
        engine_pump(|| client.process_callbacks(lobby_enter(6), |event| dispatcher.dispatch(&event)));
        assert_eq!(heard(&backend_log), vec![6]);
        assert_eq!(heard(&lobbies_log), vec![6]);
        drop(lobbies);
        engine_pump(|| client.process_callbacks(lobby_enter(7), |event| dispatcher.dispatch(&event)));
        client.run_callbacks(lobby_enter(8));
        assert_eq!(heard(&backend_log), vec![7]);
        assert!(heard(&lobbies_log).is_empty(), "a dropped sink hears nothing");
    }

    /// A pump that unwinds still clears the flag, so later host pumps keep delivering through the
    /// registration.
    #[test]
    fn an_unwinding_pump_clears_the_flag() {
        let unwound = std::panic::catch_unwind(|| engine_pump(|| panic!("callback panicked")));
        assert!(unwound.is_err());
        assert!(!in_engine_pump());
    }
}
