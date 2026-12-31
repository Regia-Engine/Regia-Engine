// SPDX-License-Identifier: MPL-2.0
//! Authored undo history metadata (`docs/specs/146-agent-workflow-addenda.md` § 2.4, ADR-16448).
//!
//! Every entry on the shared [`UndoStack`](crate::command::UndoStack) records who made it
//! (`HistoryAuthor`) and when (`utc_unix_ms`). History markers (`.regia/history/markers.ron`)
//! reuse the same author type so marker records and undo entries share one wire and display model.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Category of actor responsible for an undo entry or history marker.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryAuthorKind {
    /// Local editor user (viewport, inspector, panel, menu or shortcut edit).
    #[default]
    User,
    /// Hosted agent session or external agent client.
    Agent,
    /// Remote participant in a live co-editing session.
    Collaborator,
    /// Scoped out-of-process editor tool.
    Tool,
}

/// Author metadata attached to every undo history entry and history marker.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HistoryAuthor {
    /// Actor category: `user`, `agent`, `collaborator`, or `tool`.
    pub kind: HistoryAuthorKind,
    /// Client or agent display name (hosted agent name, tool id, or external client name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Hosted agent session id, when the edit came from a hosted session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<u64>,
    /// Monotonic turn id within the hosted session or external client turn scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    /// Co-editing participant display name, when `kind` is [`HistoryAuthorKind::Collaborator`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub participant: Option<String>,
}

impl Default for HistoryAuthor {
    fn default() -> Self {
        Self::user()
    }
}

impl HistoryAuthor {
    /// Local editor user author.
    #[must_use]
    pub fn user() -> Self {
        Self {
            kind: HistoryAuthorKind::User,
            client: None,
            session: None,
            turn: None,
            participant: None,
        }
    }

    /// Hosted or external agent author.
    #[must_use]
    pub fn agent(client: Option<String>, session: Option<u64>, turn: Option<u64>) -> Self {
        Self {
            kind: HistoryAuthorKind::Agent,
            client,
            session,
            turn,
            participant: None,
        }
    }

    /// Remote co-editing collaborator author.
    #[must_use]
    pub fn collaborator(participant: impl Into<String>) -> Self {
        Self {
            kind: HistoryAuthorKind::Collaborator,
            client: None,
            session: None,
            turn: None,
            participant: Some(participant.into()),
        }
    }

    /// Out-of-process scoped tool author.
    #[must_use]
    pub fn tool(client: impl Into<String>) -> Self {
        Self {
            kind: HistoryAuthorKind::Tool,
            client: Some(client.into()),
            session: None,
            turn: None,
            participant: None,
        }
    }

    /// Short display label for the Undo History panel's author column.
    #[must_use]
    pub fn display_label(&self) -> String {
        match self.kind {
            HistoryAuthorKind::User => "You".to_string(),
            HistoryAuthorKind::Agent => self
                .client
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Agent")
                .to_string(),
            HistoryAuthorKind::Collaborator => self
                .participant
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Collaborator")
                .to_string(),
            HistoryAuthorKind::Tool => self
                .client
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Tool")
                .to_string(),
        }
    }

    /// Whether this author belongs to the specific hosted session turn `(session_id, turn_id)`.
    #[must_use]
    pub fn is_hosted_turn(&self, session_id: u64, turn_id: u64) -> bool {
        self.kind == HistoryAuthorKind::Agent
            && self.session == Some(session_id)
            && self.turn == Some(turn_id)
    }
}

/// Current UTC wall-clock time in Unix milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Compact `HH:MM:SS` UTC clock string for UI history rows.
#[must_use]
pub fn format_utc_hms(utc_unix_ms: u64) -> String {
    let total_secs = (utc_unix_ms / 1000) % 86_400;
    let hours = total_secs / 3_600;
    let minutes = (total_secs % 3_600) / 60;
    let seconds = total_secs % 60;
    format!("{hours:02}:{minutes:02}:{seconds:02}")
}
