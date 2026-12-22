//! `run.start`: create a session, send one turn with an optional completion
//! contract, and resolve after the turn's terminal event.

use crate::completion::CompletionContract;
use crate::runtime::{RuntimeError, SessionRuntime, TurnOptions, TURN_CANCELLED_MESSAGE};
use pipishrimp_protocol::{
    CompletionState, Event, EventEnvelope, RunResult, RunStartParams, RunState, SessionCreateParams,
};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Acc {
    completion: Option<(CompletionState, Option<String>)>,
    cancelled: bool,
}

impl Acc {
    /// Fold one event of the run's turn; `Some` when it was the terminal one.
    fn fold(&mut self, has_contract: bool, ev: &Event) -> Option<(RunState, Option<String>)> {
        match ev {
            Event::StatusUpdate { message } if message == TURN_CANCELLED_MESSAGE => {
                self.cancelled = true;
                None
            }
            Event::CompletionUpdate { state, detail } => {
                self.completion = Some((*state, detail.clone()));
                None
            }
            Event::TurnComplete { .. } => Some(if self.cancelled {
                (RunState::Error, Some("cancelled".to_string()))
            } else if !has_contract {
                (RunState::Complete, None)
            } else if matches!(self.completion, Some((CompletionState::Accepted, _))) {
                (RunState::Accepted, None)
            } else {
                (
                    RunState::Error,
                    Some("turn ended without an acceptance verdict".to_string()),
                )
            }),
            Event::Error { error, .. } => Some(match &self.completion {
                Some((CompletionState::Rejected, detail)) => (
                    RunState::Rejected,
                    detail.clone().or_else(|| Some(error.clone())),
                ),
                _ => (RunState::Error, Some(error.clone())),
            }),
            _ => None,
        }
    }
}

/// Run one headless task to its end. See [`RunStartParams`].
pub async fn run_start(
    runtime: &SessionRuntime,
    p: RunStartParams,
) -> Result<RunResult, RuntimeError> {
    let never = CancellationToken::new();
    match run_start_until(runtime, p, &never).await? {
        Some(r) => Ok(r),
        None => unreachable!("the token is never cancelled"),
    }
}

/// [`run_start`] for a connection that can go away: `None` once `closed` is cancelled, and then
/// no turn of this run is left running (EOF may come between any two steps here).
pub(crate) async fn run_start_until(
    runtime: &SessionRuntime,
    p: RunStartParams,
    closed: &CancellationToken,
) -> Result<Option<RunResult>, RuntimeError> {
    let meta = runtime
        .create_session(SessionCreateParams {
            title: p.title,
            project_folder: p.project_folder,
            model: p.model.clone(),
        })
        .await?;
    if closed.is_cancelled() {
        return Ok(None);
    }
    let session_id = meta.id;
    let completion = CompletionContract::from_request(
        &p.accept_commands,
        &p.overrides.acceptance_commands,
        p.max_repair_turns,
        p.overrides.require_delivery_report,
    );
    let has_contract = completion.is_some();
    // Subscribe before sending so the terminal event cannot be missed.
    let mut rx = runtime.subscribe();
    let turn_id = runtime
        .send_turn(
            &session_id,
            &p.text,
            TurnOptions {
                model: p.model,
                permission_mode: p.permission_mode,
                completion,
                system_prompt: p.overrides.system_prompt,
                system_prompt_suffix: p.overrides.system_prompt_suffix,
                allowed_tools: p.overrides.allowed_tools,
                max_tool_rounds: p.overrides.max_tool_rounds,
                provider: p.overrides.provider,
                path_rewrites: p.overrides.path_rewrites,
                tool_gate: p.overrides.tool_gate.unwrap_or(false),
                context_window: p.overrides.context_window,
                effort: p.overrides.effort,
                orchestrator: p.overrides.orchestrator,
                continuation: false,
                images: vec![],
                unattended: p.overrides.unattended,
            },
        )
        .await?;

    let mine =
        |e: &EventEnvelope| e.session_id == session_id && e.turn_id.as_deref() == Some(&turn_id);
    let mut acc = Acc::default();
    let (state, detail) = loop {
        let recv = tokio::select! {
            biased;
            // Also true at once when the connection closed while the turn was being started.
            _ = closed.cancelled() => {
                runtime.cancel_turn(&session_id, Some(&turn_id));
                return Ok(None);
            }
            r = rx.recv() => r,
        };
        match recv {
            Ok(env) if mine(&env) => {
                if let Some(done) = acc.fold(has_contract, &env.event) {
                    break done;
                }
            }
            Ok(_) => {}
            Err(RecvError::Lagged(_)) => {
                // Live events were dropped: rebuild from the replay buffer.
                acc = Acc::default();
                let replay = runtime.replay(&session_id, 0)?;
                let mut done = None;
                for env in replay.events.iter().filter(|e| mine(e)) {
                    if let Some(d) = acc.fold(has_contract, &env.event) {
                        done = Some(d);
                        break;
                    }
                }
                if let Some(d) = done {
                    break d;
                }
            }
            Err(RecvError::Closed) => {
                break (RunState::Error, Some("event stream closed".to_string()))
            }
        }
    };
    Ok(Some(RunResult {
        session_id,
        turn_id,
        state,
        detail,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done() -> Event {
        Event::TurnComplete { token_usage: None }
    }
    fn verdict(state: CompletionState, detail: Option<&str>) -> Event {
        Event::CompletionUpdate {
            state,
            detail: detail.map(String::from),
        }
    }
    fn error(msg: &str) -> Event {
        Event::Error {
            error: msg.into(),
            token_usage: None,
        }
    }
    fn text(c: &str) -> Event {
        Event::TextDelta { content: c.into() }
    }

    #[test]
    fn without_a_contract_the_turn_end_completes_the_run() {
        let mut a = Acc::default();
        assert_eq!(
            a.fold(false, &text("hi")),
            None,
            "ordinary events are not terminal"
        );
        assert_eq!(a.fold(false, &done()), Some((RunState::Complete, None)));
    }

    #[test]
    fn with_a_contract_only_an_accepted_verdict_accepts() {
        let mut a = Acc::default();
        assert_eq!(a.fold(true, &verdict(CompletionState::Running, None)), None);
        assert_eq!(
            a.fold(true, &verdict(CompletionState::Verifying, None)),
            None
        );
        assert_eq!(
            a.fold(true, &verdict(CompletionState::Accepted, None)),
            None
        );
        assert_eq!(a.fold(true, &done()), Some((RunState::Accepted, None)));
    }

    #[test]
    fn a_contract_turn_that_ends_without_acceptance_is_an_error() {
        for last in [
            None,
            Some(CompletionState::Stalled),
            Some(CompletionState::Verifying),
        ] {
            let mut a = Acc::default();
            if let Some(s) = last {
                a.fold(true, &verdict(s, None));
            }
            let (state, detail) = a.fold(true, &done()).unwrap();
            assert_eq!(state, RunState::Error, "{last:?}");
            assert_eq!(
                detail.as_deref(),
                Some("turn ended without an acceptance verdict")
            );
        }
    }

    #[test]
    fn the_latest_verdict_wins() {
        let mut a = Acc::default();
        a.fold(true, &verdict(CompletionState::Accepted, None));
        a.fold(true, &verdict(CompletionState::Verifying, None));
        assert_eq!(a.fold(true, &done()).unwrap().0, RunState::Error);
    }

    #[test]
    fn a_rejection_reports_its_detail_else_the_error() {
        let mut a = Acc::default();
        a.fold(
            true,
            &verdict(CompletionState::Rejected, Some("tests failed")),
        );
        assert_eq!(
            a.fold(true, &error("max repair turns")),
            Some((RunState::Rejected, Some("tests failed".to_string())))
        );
        let mut a = Acc::default();
        a.fold(true, &verdict(CompletionState::Rejected, None));
        assert_eq!(
            a.fold(true, &error("max repair turns")),
            Some((RunState::Rejected, Some("max repair turns".to_string())))
        );
    }

    #[test]
    fn a_plain_error_is_an_error_even_after_progress_updates() {
        let mut a = Acc::default();
        a.fold(true, &verdict(CompletionState::Verifying, None));
        assert_eq!(
            a.fold(true, &error("provider down")),
            Some((RunState::Error, Some("provider down".to_string())))
        );
    }

    #[test]
    fn a_cancelled_turn_is_an_error_whatever_the_contract_says() {
        for has_contract in [false, true] {
            let mut a = Acc::default();
            if has_contract {
                a.fold(true, &verdict(CompletionState::Accepted, None));
            }
            let cancel = Event::StatusUpdate {
                message: TURN_CANCELLED_MESSAGE.into(),
            };
            assert_eq!(a.fold(has_contract, &cancel), None);
            assert_eq!(
                a.fold(has_contract, &done()),
                Some((RunState::Error, Some("cancelled".to_string())))
            );
        }
        // other status updates are noise
        let mut a = Acc::default();
        let other = Event::StatusUpdate {
            message: "compacting".into(),
        };
        assert_eq!(a.fold(false, &other), None);
        assert_eq!(a.fold(false, &done()), Some((RunState::Complete, None)));
    }
}
