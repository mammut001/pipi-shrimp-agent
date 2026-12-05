use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AcceptanceCommand {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl AcceptanceCommand {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            timeout_ms: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompletionContract {
    pub require_non_empty: bool,
    pub require_delivery_report: bool,
    pub acceptance_commands: Vec<AcceptanceCommand>,
    pub max_repair_turns: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompletionRecord {
    /// "pass" | "failed"
    pub status: String,
    pub repairs: u32,
    pub reasons: Vec<String>,
}

pub const DEFAULT_ACCEPTANCE_TIMEOUT_MS: u64 = 120_000;
pub const COMPLETION_MAX_REPAIR_TURNS: u32 = 1;

pub fn default_completion_contract() -> CompletionContract {
    CompletionContract {
        require_non_empty: true,
        require_delivery_report: true,
        acceptance_commands: vec![],
        max_repair_turns: COMPLETION_MAX_REPAIR_TURNS,
    }
}

impl CompletionContract {
    /// Contract used for `turn.send` with `acceptCommands`: non-empty output
    /// and passing commands, no delivery block (matches the session-goal
    /// contract in TS).
    pub fn from_accept_commands(commands: &[String]) -> Self {
        Self {
            require_non_empty: true,
            require_delivery_report: false,
            acceptance_commands: normalize_acceptance_commands(&Value::from(commands.to_vec())),
            max_repair_turns: COMPLETION_MAX_REPAIR_TURNS,
        }
    }
}

impl CompletionContract {
    /// Build the contract for a `turn.send` / `run.start` request. `None` when
    /// the request neither names acceptance commands nor asks for a delivery
    /// report (no verification at all).
    pub fn from_request(
        accept_commands: &[String],
        acceptance_commands: &[pipishrimp_protocol::AcceptanceCommandSpec],
        max_repair_turns: Option<u32>,
        require_delivery_report: Option<bool>,
    ) -> Option<Self> {
        let mut commands = normalize_acceptance_commands(&Value::from(accept_commands.to_vec()));
        for spec in acceptance_commands {
            let c = spec.command.trim();
            if c.is_empty() {
                continue;
            }
            commands.push(AcceptanceCommand {
                command: c.to_string(),
                timeout_ms: spec.timeout_ms.filter(|t| *t > 0),
            });
        }
        let require_delivery_report = require_delivery_report.unwrap_or(false);
        if commands.is_empty() && !require_delivery_report {
            return None;
        }
        Some(Self {
            require_non_empty: true,
            require_delivery_report,
            acceptance_commands: commands,
            max_repair_turns: max_repair_turns.unwrap_or(COMPLETION_MAX_REPAIR_TURNS),
        })
    }
}

/// Accepts an array of strings and/or `{command, timeoutMs}` objects; anything
/// else is dropped (port of `normalizeAcceptanceCommands`).
pub fn normalize_acceptance_commands(raw: &Value) -> Vec<AcceptanceCommand> {
    let Some(items) = raw.as_array() else {
        return vec![];
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            Value::String(s) => {
                let c = s.trim();
                if !c.is_empty() {
                    out.push(AcceptanceCommand::new(c));
                }
            }
            Value::Object(o) => {
                if let Some(c) = o
                    .get("command")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                {
                    let timeout_ms = o
                        .get("timeoutMs")
                        .and_then(Value::as_f64)
                        .filter(|t| t.is_finite() && *t > 0.0)
                        .map(|t| t.floor() as u64);
                    out.push(AcceptanceCommand {
                        command: c.to_string(),
                        timeout_ms,
                    });
                }
            }
            _ => {}
        }
    }
    out
}

pub fn parse_acceptance_commands_text(text: &str) -> Vec<AcceptanceCommand> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(AcceptanceCommand::new)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_mixed_input() {
        let v = json!(["  cargo test ", "", {"command": "ls", "timeoutMs": 1500.7}, {"command": " "}, 5, {"command":"x","timeoutMs":-1}]);
        let got = normalize_acceptance_commands(&v);
        assert_eq!(
            got,
            vec![
                AcceptanceCommand::new("cargo test"),
                AcceptanceCommand {
                    command: "ls".into(),
                    timeout_ms: Some(1500)
                },
                AcceptanceCommand::new("x"),
            ]
        );
        assert!(normalize_acceptance_commands(&json!("nope")).is_empty());
    }

    #[test]
    fn text_parsing_skips_blank_lines() {
        let got = parse_acceptance_commands_text("a\n\n  b  \n");
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].command, "b");
    }
}
