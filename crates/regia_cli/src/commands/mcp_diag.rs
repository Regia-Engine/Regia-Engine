// SPDX-License-Identifier: MPL-2.0
//! Subscription state for `regia mcp` resource push (specs/23 § 3.7, ADR-16399).
//!
//! `resources/subscribe` is the method specs/23 names. rmcp 3.9 also has
//! `subscriptions/listen`; both paths share this watch so a change notifies once per quiet window.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use regia_agent::diag_push::{
    DIAGNOSTICS_LATEST_URI, LOGS_RECENT_URI, PushError, PushResource, PushWatch, parse_push_resource,
};
use rmcp::model::ResourceUpdatedNotificationParam;
use rmcp::service::{Peer, RoleServer, SubscriptionSink};
use serde_json::Value;

/// One MCP server's subscriptions, peers and listen sinks.
pub(crate) struct DiagHub {
    watch: Mutex<PushWatch>,
    counts: Mutex<BTreeMap<String, u32>>,
    peers: Mutex<Vec<Peer<RoleServer>>>,
    sinks: Mutex<Vec<(String, SubscriptionSink)>>,
    polling: AtomicBool,
    origin: Instant,
}

impl DiagHub {
    pub(crate) fn new() -> Self {
        Self {
            watch: Mutex::new(PushWatch::new()),
            counts: Mutex::new(BTreeMap::new()),
            peers: Mutex::new(Vec::new()),
            sinks: Mutex::new(Vec::new()),
            polling: AtomicBool::new(false),
            origin: Instant::now(),
        }
    }

    /// Milliseconds since this hub was created. The quiet window uses this clock.
    pub(crate) fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Remember the stdio (or HTTP) client once. A second initialize does not add another
    /// copy of the same session, so one change produces one notification.
    pub(crate) fn note_peer(&self, peer: Peer<RoleServer>) {
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        if peers.is_empty() {
            peers.push(peer);
        }
    }

    /// True the first time a poller should start.
    pub(crate) fn start_poller(&self) -> bool {
        !self.polling.swap(true, Ordering::AcqRel)
    }

    /// Subscribe `uri`, counting overlapping subscribe and listen calls.
    ///
    /// # Errors
    ///
    /// [`PushError::NotSubscribable`] when `uri` is not logs or diagnostics.
    pub(crate) fn subscribe(&self, uri: &str) -> Result<(), PushError> {
        self.retain(uri, true)
    }

    /// Unsubscribe one overlapping subscribe or listen call.
    ///
    /// # Errors
    ///
    /// [`PushError::NotSubscribable`] when `uri` is not logs or diagnostics.
    pub(crate) fn unsubscribe(&self, uri: &str) -> Result<(), PushError> {
        self.retain(uri, false)
    }

    fn retain(&self, uri: &str, add: bool) -> Result<(), PushError> {
        let canonical = match parse_push_resource(uri) {
            Some(PushResource::Logs) => LOGS_RECENT_URI.to_string(),
            Some(PushResource::Diagnostics) => DIAGNOSTICS_LATEST_URI.to_string(),
            None => return Err(PushError::NotSubscribable),
        };
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        let mut watch = self.watch.lock().unwrap_or_else(PoisonError::into_inner);
        if add {
            let count = counts.entry(canonical.clone()).or_insert(0);
            *count = count.saturating_add(1);
            if *count == 1 {
                watch.subscribe(&canonical)?;
            }
        } else {
            // End the map borrow before remove. A count of zero drops the watch slot.
            let stop = if let Some(count) = counts.get_mut(&canonical) {
                *count = count.saturating_sub(1);
                *count == 0
            } else {
                false
            };
            if stop {
                counts.remove(&canonical);
                watch.unsubscribe(&canonical)?;
            }
        }
        Ok(())
    }

    pub(crate) fn add_sink(&self, key: String, sink: SubscriptionSink) {
        self.sinks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((key, sink));
    }

    pub(crate) fn remove_sink(&self, key: &str) {
        self.sinks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(id, _)| id != key);
    }

    /// Whether any client is subscribed: without one a poll has nobody to tell.
    pub(crate) fn has_subscribers(&self) -> bool {
        self.watch
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .has_subscribers()
    }

    /// URIs whose error projection just finished a quiet window.
    pub(crate) fn observe_bodies(&self, logs: &Value, diagnostics: &Value, now_ms: u64) -> Vec<String> {
        let mut watch = self.watch.lock().unwrap_or_else(PoisonError::into_inner);
        if !watch.has_subscribers() {
            return Vec::new();
        }
        let mut uris = Vec::new();
        if watch.observe(LOGS_RECENT_URI, logs, now_ms) {
            uris.push(LOGS_RECENT_URI.to_string());
        }
        if watch.observe(DIAGNOSTICS_LATEST_URI, diagnostics, now_ms) {
            uris.push(DIAGNOSTICS_LATEST_URI.to_string());
        }
        uris
    }

    /// Send `notifications/resources/updated` to the initialized client and every listen sink.
    pub(crate) async fn fanout(&self, uris: &[String]) {
        let peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner).clone();
        for peer in &peers {
            for uri in uris {
                let _ = peer
                    .notify_resource_updated(ResourceUpdatedNotificationParam::new(uri.clone()))
                    .await;
            }
        }
        let sinks = self.sinks.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let mut dead = Vec::new();
        for (key, sink) in &sinks {
            for uri in uris {
                if sink.notify_resource_updated(uri.clone()).await.is_err() {
                    dead.push(key.clone());
                    break;
                }
            }
        }
        if !dead.is_empty() {
            self.sinks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .retain(|(key, _)| !dead.contains(key));
        }
    }
}
