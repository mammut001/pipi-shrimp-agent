//! Completion gate: contract, delivery-report parsing, evaluation, stall
//! detection, acceptance-command runner and ledger. Port of
//! `src/services/completion/*`.

pub mod acceptance;
pub mod contract;
pub mod delivery;
pub mod evaluate;
pub mod ledger;
pub mod stall;

pub use acceptance::{
    baseline_note, format_acceptance_output_for_repair, run_acceptance_commands,
    AcceptanceCommandResult, AcceptanceRunStatus,
};
pub use contract::{
    default_completion_contract, normalize_acceptance_commands, AcceptanceCommand,
    CompletionContract, CompletionRecord, COMPLETION_MAX_REPAIR_TURNS,
    DEFAULT_ACCEPTANCE_TIMEOUT_MS,
};
pub use delivery::{
    parse_delivery_report, strip_delivery, DeliveryFilter, DeliveryParseFailureKind,
    DeliveryReport, DELIVERY_EXAMPLE,
};
pub use evaluate::{
    acceptance_failure_tail, build_completion_repair_message, build_repair_user_message,
    evaluate_completion, CompletionEvaluation, CompletionFailureReason,
};
pub use ledger::{
    append_completion_ledger_entry, estimate_cost_usd, render_completion_ledger_markdown,
    CompletionLedger, CompletionLedgerEntry, LedgerTotals,
};
pub use stall::{build_stall_nudge, detect_stall, StallSignal, StallSignalInput};

/// Mirror of `CompletionRejectedError`.
#[derive(Debug, Clone, thiserror::Error)]
#[error("Completion rejected: {}", .reasons.join("; "))]
pub struct CompletionRejected {
    pub reasons: Vec<String>,
    pub command_outputs: Vec<String>,
    pub stalled: bool,
}
