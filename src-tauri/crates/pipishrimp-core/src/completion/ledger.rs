use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CompletionLedgerEntry {
    /// "pass" | "failed"
    pub status: String,
    pub repairs: u32,
    pub reasons: Vec<String>,
    pub model_trail: Vec<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
    pub acceptance_commands: Vec<String>,
    /// Unix milliseconds.
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct LedgerTotals {
    pub turns: usize,
    pub repairs: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub estimated_cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct CompletionLedger {
    pub entries: Vec<CompletionLedgerEntry>,
    pub totals: LedgerTotals,
}

const MAX_LEDGER_ENTRIES: usize = 200;

fn round6(v: f64) -> f64 {
    (v * 1_000_000.0).round() / 1_000_000.0
}

pub fn estimate_cost_usd(
    input_tokens: u64,
    output_tokens: u64,
    input_per_million: Option<f64>,
    output_per_million: Option<f64>,
) -> Option<f64> {
    let (i, o) = (input_per_million?, output_per_million?);
    Some(round6(
        input_tokens as f64 / 1e6 * i + output_tokens as f64 / 1e6 * o,
    ))
}

/// Append an entry (keeping the last 200) and recompute totals. A single
/// entry with unknown cost makes the total unknown, like the TS version.
pub fn append_completion_ledger_entry(
    mut ledger: CompletionLedger,
    entry: CompletionLedgerEntry,
) -> CompletionLedger {
    ledger.entries.push(entry);
    if ledger.entries.len() > MAX_LEDGER_ENTRIES {
        let drop = ledger.entries.len() - MAX_LEDGER_ENTRIES;
        ledger.entries.drain(..drop);
    }
    let mut cost = Some(0.0);
    for e in &ledger.entries {
        cost = match (cost, e.estimated_cost_usd) {
            (Some(c), Some(x)) => Some(c + x),
            _ => None,
        };
    }
    ledger.totals = LedgerTotals {
        turns: ledger.entries.len(),
        repairs: ledger.entries.iter().map(|e| e.repairs).sum(),
        input_tokens: ledger.entries.iter().map(|e| e.input_tokens).sum(),
        output_tokens: ledger.entries.iter().map(|e| e.output_tokens).sum(),
        estimated_cost_usd: cost.map(round6),
    };
    ledger
}

fn fmt_cost(c: Option<f64>) -> String {
    c.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into())
}

pub fn render_completion_ledger_markdown(ledger: &CompletionLedger) -> String {
    let t = &ledger.totals;
    let mut lines = vec![
        "# Completion Ledger".to_string(),
        String::new(),
        format!("- turns: {}", t.turns),
        format!("- repairs: {}", t.repairs),
        format!("- input_tokens: {}", t.input_tokens),
        format!("- output_tokens: {}", t.output_tokens),
        format!("- estimated_cost_usd: {}", fmt_cost(t.estimated_cost_usd)),
        String::new(),
    ];
    for e in &ledger.entries {
        let when = chrono::DateTime::from_timestamp_millis(e.timestamp)
            .map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| e.timestamp.to_string());
        lines.push(format!("## {when} · {} · repairs={}", e.status, e.repairs));
        lines.push(format!(
            "- models: {}",
            if e.model_trail.is_empty() {
                "(unknown)".to_string()
            } else {
                e.model_trail.join(" -> ")
            }
        ));
        lines.push(format!(
            "- tokens: {} in / {} out · cost_usd={}",
            e.input_tokens,
            e.output_tokens,
            fmt_cost(e.estimated_cost_usd)
        ));
        lines.push(format!(
            "- acceptance: {}",
            if e.acceptance_commands.is_empty() {
                "(none)".to_string()
            } else {
                e.acceptance_commands.join(" | ")
            }
        ));
        lines.push(if e.reasons.is_empty() {
            "- reasons: (none)".to_string()
        } else {
            format!("- reasons: {}", e.reasons.join("; "))
        });
        lines.push(String::new());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(status: &str, repairs: u32, cost: Option<f64>) -> CompletionLedgerEntry {
        CompletionLedgerEntry {
            status: status.into(),
            repairs,
            reasons: if status == "failed" {
                vec!["acceptance_failed: x".into()]
            } else {
                vec![]
            },
            model_trail: vec!["m1".into(), "m2".into()],
            input_tokens: 100,
            output_tokens: 50,
            estimated_cost_usd: cost,
            acceptance_commands: vec!["a".into(), "b".into()],
            timestamp: 0,
        }
    }

    #[test]
    fn totals_and_unknown_cost() {
        let l = append_completion_ledger_entry(
            CompletionLedger::default(),
            entry("pass", 0, Some(0.5)),
        );
        let l = append_completion_ledger_entry(l, entry("failed", 1, Some(0.25)));
        assert_eq!(l.totals.turns, 2);
        assert_eq!(l.totals.repairs, 1);
        assert_eq!(l.totals.input_tokens, 200);
        assert_eq!(l.totals.estimated_cost_usd, Some(0.75));
        let l = append_completion_ledger_entry(l, entry("pass", 0, None));
        assert_eq!(l.totals.estimated_cost_usd, None);
    }

    #[test]
    fn caps_entries() {
        let mut l = CompletionLedger::default();
        for _ in 0..205 {
            l = append_completion_ledger_entry(l, entry("pass", 0, None));
        }
        assert_eq!(l.entries.len(), 200);
    }

    #[test]
    fn markdown_render() {
        let l =
            append_completion_ledger_entry(CompletionLedger::default(), entry("failed", 1, None));
        let md = render_completion_ledger_markdown(&l);
        assert!(md.starts_with("# Completion Ledger"));
        assert!(md.contains("- estimated_cost_usd: unknown"));
        assert!(md.contains("## 1970-01-01 00:00:00 UTC · failed · repairs=1"));
        assert!(md.contains("- models: m1 -> m2"));
        assert!(md.contains("- acceptance: a | b"));
        assert!(md.contains("- reasons: acceptance_failed: x"));
        assert_eq!(
            estimate_cost_usd(1_000_000, 500_000, Some(3.0), Some(15.0)),
            Some(10.5)
        );
        assert_eq!(estimate_cost_usd(1, 1, None, Some(1.0)), None);
    }
}
