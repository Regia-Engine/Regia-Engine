// SPDX-License-Identifier: MPL-2.0
//! Maker-issued, run-scoped protocol grants. Tokens never come from request parameters.
use std::path::PathBuf;
use std::sync::Arc;

use regia_app::prelude::*;

use crate::protocol::RpcError;
use crate::schema::{MethodSchema, Permission};
use crate::scope::{ToolScope, ToolTokens};

/// In-memory automation tokens for one running project.
#[derive(Resource, Clone)]
pub struct AutomationTokens {
    tokens: ToolTokens,
    root: PathBuf,
}

impl AutomationTokens {
    /// Creates an empty grant registry for a project root.
    #[must_use]
    pub fn new(root: PathBuf) -> Self {
        Self {
            tokens: ToolTokens::new(),
            root,
        }
    }

    /// Issues a scoped token from a trusted local host. No protocol method exposes this operation.
    /// The permission profile still applies; tools, builds and approvals are never granted.
    pub fn issue(&self, scope: ToolScope) -> (String, u64) {
        let (token, scope) = self.tokens.issue(scope);
        regia_core::privacy::add_secret(&token);
        (token, scope.id)
    }

    /// Revokes a run's token, including requests already waiting for dispatch.
    pub fn revoke(&self, id: u64) {
        self.tokens.revoke(id);
    }

    pub(crate) fn revoke_all(&self) {
        self.tokens.revoke_all();
    }

    pub(crate) fn from_launch(root: PathBuf) -> Self {
        let tokens = Self::new(root);
        if let Ok(token) = std::env::var("REGIA_AUTOMATION_TOKEN")
            && token.len() == 64
            && token.bytes().all(|b| b.is_ascii_hexdigit())
        {
            let methods = std::env::var("REGIA_AUTOMATION_METHODS")
                .unwrap_or_default()
                .split(',')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            let scope = ToolScope::new(
                "maker-run",
                [
                    Permission::Read,
                    Permission::Play,
                    Permission::EditScene,
                    Permission::Assets,
                ],
                methods,
            );
            regia_core::privacy::add_secret(&token);
            tokens.tokens.issue_named(token, scope);
        }
        tokens
    }

    pub(crate) fn issue_device_launch(&self, token: String) {
        regia_core::privacy::add_secret(&token);
        self.tokens.issue_named(
            token,
            ToolScope::new(
                "maker-device-run",
                [
                    Permission::Read,
                    Permission::Play,
                    Permission::EditScene,
                    Permission::Assets,
                ],
                vec!["*".into()],
            ),
        );
    }

    pub(crate) fn lookup(&self, token: &str) -> Option<AutomationContext> {
        self.tokens.lookup(token).map(|scope| AutomationContext {
            registry: self.clone(),
            scope,
        })
    }
}

/// Authenticated grant carried through nested dispatch. It is never populated from JSON labels.
#[derive(Resource, Clone)]
pub(crate) struct AutomationContext {
    registry: AutomationTokens,
    scope: Arc<ToolScope>,
}

impl AutomationContext {
    /// Whether the run grant may hold `permission`.
    pub(crate) fn allows_permission(&self, permission: Permission) -> bool {
        matches!(
            permission,
            Permission::Read | Permission::Play | Permission::EditScene | Permission::Assets
        ) && self.scope.allows_permission(permission)
    }

    fn check_live(&self, world: &mut World) -> Result<(), RpcError> {
        crate::seat::current(world);
        if !self.registry.tokens.is_live(self.scope.id) || self.registry.root != crate::seat::root(world) {
            return Err(crate::seat::error(
                "seat_grant_revoked",
                "The automation grant ended or the project seat changed",
            ));
        }
        Ok(())
    }

    fn out_of_scope() -> RpcError {
        crate::seat::error(
            "seat_grant_scope",
            "The maker's run grant does not include this operation",
        )
    }

    /// [`Self::check`] for a `name` that is no method.
    pub(crate) fn check_unknown(&self, world: &mut World, name: &str) -> Result<(), RpcError> {
        self.check_live(world)?;
        if self.scope.allows_method(name) {
            Ok(())
        } else {
            Err(Self::out_of_scope())
        }
    }

    pub(crate) fn check(&self, world: &mut World, method: &MethodSchema) -> Result<(), RpcError> {
        self.check_live(world)?;
        if !self.allows_permission(method.permission)
            || !self.scope.allows_method(method.name)
            || matches!(
                method.name,
                "editor.agent_sessions"
                    | "agent.panel"
                    | "editor.seat_client"
                    | "editor.command"
                    | "editor.menu_invoke"
                    | "editor.notifications_action"
            )
        {
            return Err(Self::out_of_scope());
        }
        Ok(())
    }
}
