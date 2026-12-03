//! `pipishrimp run`: headless client.

use std::io::Write;

use pipishrimp_protocol::{
    ClientKind, CompletionState, Event, PermissionDecision, PermissionMode, RiskLevel,
};

use crate::client::{turn_params, Client, EventRx};
use crate::onboarding::resolve::Resolved;
use crate::session;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_USAGE: i32 = 2;

pub struct RunOptions {
    pub prompt: String,
    pub json: bool,
    pub accept: Vec<String>,
    pub permission_mode: PermissionMode,
    pub resolved: Option<Resolved>,
}

/// Decide a permission request without a human.
pub fn auto_decision(mode: PermissionMode, risk: RiskLevel) -> PermissionDecision {
    match mode {
        PermissionMode::AllowAll => PermissionDecision::AllowOnce,
        PermissionMode::AllowReadOnly if risk == RiskLevel::Low => PermissionDecision::AllowOnce,
        _ => PermissionDecision::Deny,
    }
}

pub async fn run_headless<O: Write, E: Write>(
    client: Client,
    mut events: EventRx,
    opts: RunOptions,
    out: &mut O,
    err: &mut E,
) -> i32 {
    let sid = match session::start(
        &client,
        ClientKind::Headless,
        vec![],
        opts.resolved.as_ref(),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "error: {e}");
            return EXIT_FAILED;
        }
    };
    let params = turn_params(&sid, &opts.prompt, Some(opts.permission_mode), opts.accept.clone());
    if let Err(e) = client.turn_send(params).await {
        let _ = writeln!(err, "error: {e}");
        return EXIT_FAILED;
    }

    let mut state: Option<CompletionState> = None;
    let mut failed = false;
    let mut finished = false;
    while let Some(env) = events.recv().await {
        if opts.json {
            if let Ok(line) = serde_json::to_string(&env) {
                let _ = writeln!(out, "{line}");
            }
        }
        match env.event {
            Event::TextDelta { content } => {
                if !opts.json {
                    let _ = write!(out, "{content}");
                    let _ = out.flush();
                }
            }
            Event::ToolCall { tool } if !opts.json => {
                let _ = writeln!(err, "[tool] {}", tool.name);
            }
            Event::StatusUpdate { message } if !opts.json => {
                let _ = writeln!(err, "[status] {message}");
            }
            Event::PermissionRequest { request_id, risk, tool, .. } => {
                let d = auto_decision(opts.permission_mode, risk);
                if !opts.json {
                    let _ = writeln!(err, "[permission] {} -> {:?}", tool.name, d);
                }
                if let Err(e) = client.permission_respond(&request_id, d).await {
                    let _ = writeln!(err, "error: {e}");
                    failed = true;
                    break;
                }
            }
            Event::CompletionUpdate { state: s, detail } => {
                if !opts.json {
                    let _ = writeln!(err, "[completion] {:?} {}", s, detail.unwrap_or_default());
                }
                state = Some(s);
            }
            Event::Error { error } => {
                if !opts.json {
                    let _ = writeln!(err, "error: {error}");
                }
                failed = true;
                finished = true;
                break;
            }
            Event::TurnComplete { .. } => {
                finished = true;
                // Verification may still report after turn_complete; stop here only
                // when no acceptance gate was requested or it already settled.
                if opts.accept.is_empty()
                    || matches!(state, Some(CompletionState::Accepted | CompletionState::Rejected))
                {
                    break;
                }
            }
            _ => {}
        }
        if matches!(state, Some(CompletionState::Accepted | CompletionState::Rejected)) && finished {
            break;
        }
    }
    if !opts.json && !failed {
        let _ = writeln!(out);
    }
    if failed || !finished {
        if !finished && !failed {
            let _ = writeln!(err, "error: core closed before the turn completed");
        }
        return EXIT_FAILED;
    }
    match state {
        Some(CompletionState::Rejected) => EXIT_FAILED,
        Some(CompletionState::Accepted) => EXIT_OK,
        _ if !opts.accept.is_empty() => {
            let _ = writeln!(err, "error: acceptance was not confirmed");
            EXIT_FAILED
        }
        _ => EXIT_OK,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock;
    use pipishrimp_protocol::ToolCall;

    async fn run(script: Vec<Event>, mode: PermissionMode, accept: Vec<String>, json: bool)
        -> (i32, String, String, mock::Received)
    {
        let (t, rec) = mock::spawn(script);
        let (c, ev) = Client::connect(Box::new(t));
        let (mut o, mut e) = (Vec::new(), Vec::new());
        let code = run_headless(
            c,
            ev,
            RunOptions { prompt: "go".into(), json, accept, permission_mode: mode, resolved: None },
            &mut o,
            &mut e,
        )
        .await;
        (code, String::from_utf8(o).unwrap(), String::from_utf8(e).unwrap(), rec)
    }

    fn text(s: &str) -> Event {
        Event::TextDelta { content: s.into() }
    }

    #[tokio::test]
    async fn plain_text_complete() {
        let (code, out, _, rec) = run(
            vec![text("hel"), text("lo"), Event::TurnComplete { token_usage: None }],
            PermissionMode::Deny,
            vec![],
            false,
        )
        .await;
        assert_eq!(code, 0);
        assert_eq!(out, "hello\n");
        let sent = rec.lock().unwrap();
        let turn = sent.iter().find(|(m, _)| m == "turn.send").unwrap();
        assert_eq!(turn.1["permissionMode"], "deny");
    }

    #[tokio::test]
    async fn json_lines() {
        let (code, out, _, _) = run(
            vec![text("x"), Event::TurnComplete { token_usage: None }],
            PermissionMode::Deny,
            vec![],
            true,
        )
        .await;
        assert_eq!(code, 0);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 2);
        let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["type"], "text_delta");
        assert_eq!(v["seq"], 1);
    }

    #[tokio::test]
    async fn acceptance_outcomes() {
        let acc = |s| Event::CompletionUpdate { state: s, detail: None };
        let done = || Event::TurnComplete { token_usage: None };
        let (c, ..) = run(vec![done(), acc(CompletionState::Accepted)], PermissionMode::Deny,
            vec!["true".into()], false).await;
        assert_eq!(c, 0);
        let (c, ..) = run(vec![acc(CompletionState::Rejected), done()], PermissionMode::Deny,
            vec!["false".into()], false).await;
        assert_eq!(c, 1);
    }

    #[tokio::test]
    async fn error_event_is_exit_1() {
        let (code, _, err, _) = run(
            vec![Event::Error { error: "boom".into() }],
            PermissionMode::Deny,
            vec![],
            false,
        )
        .await;
        assert_eq!(code, 1);
        assert!(err.contains("boom"));
    }

    #[tokio::test]
    async fn permission_policy_applied() {
        let req = |risk| Event::PermissionRequest {
            request_id: "p1".into(),
            tool: ToolCall { id: "c".into(), name: "bash".into(), arguments: "{}".into() },
            risk,
            suggested_scope: None,
        };
        let script = |r| vec![req(r), Event::TurnComplete { token_usage: None }];
        let (code, _, _, rec) = run(script(RiskLevel::High), PermissionMode::Deny, vec![], false).await;
        assert_eq!(code, 0);
        {
            let sent = rec.lock().unwrap();
            let p = sent.iter().find(|(m, _)| m == "permission.respond").unwrap();
            assert_eq!(p.1["decision"], "deny");
        }
        let (_, _, _, rec) = run(script(RiskLevel::Low), PermissionMode::AllowReadOnly, vec![], false).await;
        let d = rec.lock().unwrap().iter().find(|(m, _)| m == "permission.respond").unwrap().1["decision"].clone();
        assert_eq!(d, "allow_once");
    }

    #[test]
    fn auto_decisions() {
        use PermissionMode::*;
        assert_eq!(auto_decision(AllowAll, RiskLevel::High), PermissionDecision::AllowOnce);
        assert_eq!(auto_decision(AllowReadOnly, RiskLevel::Medium), PermissionDecision::Deny);
        assert_eq!(auto_decision(Ask, RiskLevel::Low), PermissionDecision::Deny);
    }
}
