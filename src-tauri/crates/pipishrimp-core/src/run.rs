//! `run.start`: create a session, send one turn with an optional completion
//! contract, and resolve after the turn's terminal event.

use crate::completion::CompletionContract;
use crate::runtime::{RuntimeError, SessionRuntime, TurnOptions, TURN_CANCELLED_MESSAGE};
use pipishrimp_protocol::{
    CompletionState, Event, EventEnvelope, RunResult, RunStartParams, RunState, SessionCreateParams,
};
use tokio::sync::broadcast::error::RecvError;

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
            Event::Error { error } => Some(match &self.completion {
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
    let meta = runtime
        .create_session(SessionCreateParams {
            title: p.title,
            project_folder: p.project_folder,
            model: p.model.clone(),
        })
        .await?;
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
                allowed_tools: p.overrides.allowed_tools,
                max_tool_rounds: p.overrides.max_tool_rounds,
                provider: p.overrides.provider,
                path_rewrites: p.overrides.path_rewrites,
                tool_gate: p.overrides.tool_gate.unwrap_or(false),
                context_window: p.overrides.context_window,
                orchestrator: p.overrides.orchestrator,
                continuation: false,
            },
        )
        .await?;

    let mine =
        |e: &EventEnvelope| e.session_id == session_id && e.turn_id.as_deref() == Some(&turn_id);
    let mut acc = Acc::default();
    let (state, detail) = loop {
        match rx.recv().await {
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
    Ok(RunResult {
        session_id,
        turn_id,
        state,
        detail,
    })
}
