//! Permission gate implementations.

use crate::traits::{PermissionGate, PermissionQuery};
use async_trait::async_trait;
use pipishrimp_protocol::{PermissionDecision, PermissionMode};
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

/// Static decision for the non-interactive modes. `None` means "ask".
///
/// * `AllowAll`: allow.
/// * `AllowReadOnly`: allow `read_only` tools (any risk), deny the rest.
/// * `Deny`: deny everything, including read-only tools.
pub fn static_policy(mode: PermissionMode, read_only: bool) -> Option<PermissionDecision> {
    match mode {
        PermissionMode::AllowAll => Some(PermissionDecision::AllowOnce),
        // `Deny` refuses everything, read-only tools included.
        PermissionMode::Deny => Some(PermissionDecision::Deny),
        PermissionMode::AllowReadOnly => Some(if read_only {
            PermissionDecision::AllowOnce
        } else {
            PermissionDecision::Deny
        }),
        PermissionMode::Ask => None,
    }
}

/// Headless gate: applies [`static_policy`]; `Ask` is denied because nobody can
/// answer (safe default, design doc §7).
#[derive(Debug, Default, Clone, Copy)]
pub struct PolicyGate;

#[async_trait]
impl PermissionGate for PolicyGate {
    async fn decide(&self, q: &PermissionQuery, _cancel: &CancellationToken) -> PermissionDecision {
        if q.destructive.is_some() {
            return PermissionDecision::Deny; // nobody can confirm
        }
        static_policy(q.mode, q.read_only).unwrap_or(PermissionDecision::Deny)
    }
}

/// Gate for clients that can answer (`permission.respond`). In `Ask` mode it
/// announces the request, then blocks until `respond` is called or the turn is
/// cancelled.
#[derive(Default)]
pub struct InteractiveGate {
    pending: Mutex<HashMap<String, oneshot::Sender<PermissionDecision>>>,
}

impl InteractiveGate {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl PermissionGate for InteractiveGate {
    async fn decide(&self, q: &PermissionQuery, cancel: &CancellationToken) -> PermissionDecision {
        if q.destructive.is_none() {
            if let Some(d) = static_policy(q.mode, q.read_only) {
                return d;
            }
        } else if q.mode == PermissionMode::AllowReadOnly || q.mode == PermissionMode::Deny {
            // Policy modes that refuse writes also refuse destructive calls.
            return PermissionDecision::Deny;
        }
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap()
            .insert(q.request_id.clone(), tx);
        (q.announce)();
        let decision = tokio::select! {
            d = rx => d.unwrap_or(PermissionDecision::Deny),
            _ = cancel.cancelled() => PermissionDecision::Deny,
        };
        self.pending.lock().unwrap().remove(&q.request_id);
        decision
    }

    fn respond(&self, request_id: &str, decision: PermissionDecision) -> bool {
        match self.pending.lock().unwrap().remove(request_id) {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }
}
