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

#[cfg(test)]
mod tests {
    use super::*;
    use pipishrimp_protocol::{RiskLevel, ToolCall};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    const MODES: [PermissionMode; 4] = [
        PermissionMode::Ask,
        PermissionMode::Deny,
        PermissionMode::AllowReadOnly,
        PermissionMode::AllowAll,
    ];

    fn query(
        mode: PermissionMode,
        read_only: bool,
        destructive: Option<&str>,
        announced: &Arc<AtomicUsize>,
    ) -> PermissionQuery {
        let announced = announced.clone();
        PermissionQuery {
            session_id: "s".into(),
            request_id: "r1".into(),
            tool: ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: "{}".into(),
                extra_content: None,
            },
            read_only,
            risk: RiskLevel::High,
            mode,
            destructive: destructive.map(String::from),
            announce: Arc::new(move || {
                announced.fetch_add(1, Ordering::SeqCst);
            }),
        }
    }

    #[test]
    fn static_policy_matrix() {
        use PermissionDecision::*;
        for read_only in [true, false] {
            assert_eq!(
                static_policy(PermissionMode::AllowAll, read_only),
                Some(AllowOnce)
            );
            assert_eq!(static_policy(PermissionMode::Deny, read_only), Some(Deny));
            assert_eq!(static_policy(PermissionMode::Ask, read_only), None);
        }
        assert_eq!(
            static_policy(PermissionMode::AllowReadOnly, true),
            Some(AllowOnce)
        );
        assert_eq!(
            static_policy(PermissionMode::AllowReadOnly, false),
            Some(Deny)
        );
    }

    #[tokio::test]
    async fn headless_gate_never_allows_a_destructive_call_in_any_mode() {
        let n = Arc::new(AtomicUsize::new(0));
        for mode in MODES {
            for read_only in [true, false] {
                let q = query(mode, read_only, Some("rm -rf"), &n);
                let d = PolicyGate.decide(&q, &CancellationToken::new()).await;
                assert_eq!(
                    d,
                    PermissionDecision::Deny,
                    "{mode:?} read_only={read_only}"
                );
            }
        }
        assert_eq!(
            n.load(Ordering::SeqCst),
            0,
            "a headless gate never announces"
        );
    }

    #[tokio::test]
    async fn headless_gate_denies_ask_because_nobody_can_answer() {
        let n = Arc::new(AtomicUsize::new(0));
        let q = query(PermissionMode::Ask, false, None, &n);
        assert_eq!(
            PolicyGate.decide(&q, &CancellationToken::new()).await,
            PermissionDecision::Deny
        );
        let q = query(PermissionMode::AllowAll, false, None, &n);
        assert_eq!(
            PolicyGate.decide(&q, &CancellationToken::new()).await,
            PermissionDecision::AllowOnce
        );
    }

    #[tokio::test]
    async fn interactive_gate_answers_static_modes_without_asking() {
        let gate = InteractiveGate::new();
        let n = Arc::new(AtomicUsize::new(0));
        let q = query(PermissionMode::AllowAll, false, None, &n);
        assert_eq!(
            gate.decide(&q, &CancellationToken::new()).await,
            PermissionDecision::AllowOnce
        );
        let q = query(PermissionMode::Deny, true, None, &n);
        assert_eq!(
            gate.decide(&q, &CancellationToken::new()).await,
            PermissionDecision::Deny
        );
        assert_eq!(n.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn destructive_calls_ask_even_in_allow_all_but_refusing_modes_refuse() {
        let gate = Arc::new(InteractiveGate::new());
        let n = Arc::new(AtomicUsize::new(0));

        // refusing modes: denied outright, nobody is asked
        for mode in [PermissionMode::Deny, PermissionMode::AllowReadOnly] {
            let q = query(mode, false, Some("rm -rf"), &n);
            assert_eq!(
                gate.decide(&q, &CancellationToken::new()).await,
                PermissionDecision::Deny,
                "{mode:?}"
            );
        }
        assert_eq!(n.load(Ordering::SeqCst), 0);

        // AllowAll: still asks, and the answer decides
        let q = query(PermissionMode::AllowAll, false, Some("rm -rf"), &n);
        let g = gate.clone();
        let task = tokio::spawn(async move { g.decide(&q, &CancellationToken::new()).await });
        while n.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(gate.respond("r1", PermissionDecision::AllowOnce));
        assert_eq!(task.await.unwrap(), PermissionDecision::AllowOnce);
    }

    #[tokio::test]
    async fn ask_blocks_until_answered_and_a_cancelled_turn_denies() {
        let gate = Arc::new(InteractiveGate::new());
        let n = Arc::new(AtomicUsize::new(0));

        let q = query(PermissionMode::Ask, false, None, &n);
        let cancel = CancellationToken::new();
        let (g, c) = (gate.clone(), cancel.clone());
        let task = tokio::spawn(async move { g.decide(&q, &c).await });
        while n.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(!task.is_finished(), "still waiting for the client");
        cancel.cancel();
        assert_eq!(task.await.unwrap(), PermissionDecision::Deny);
        // the cancelled request no longer accepts an answer
        assert!(!gate.respond("r1", PermissionDecision::AllowOnce));
    }

    #[tokio::test]
    async fn respond_to_an_unknown_request_is_false_and_each_answer_counts_once() {
        let gate = Arc::new(InteractiveGate::new());
        assert!(!gate.respond("nope", PermissionDecision::AllowOnce));

        let n = Arc::new(AtomicUsize::new(0));
        let q = query(PermissionMode::Ask, false, None, &n);
        let g = gate.clone();
        let task = tokio::spawn(async move { g.decide(&q, &CancellationToken::new()).await });
        while n.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(gate.respond("r1", PermissionDecision::AllowSession));
        assert!(
            !gate.respond("r1", PermissionDecision::Deny),
            "second answer is ignored"
        );
        assert_eq!(task.await.unwrap(), PermissionDecision::AllowSession);
    }
}
