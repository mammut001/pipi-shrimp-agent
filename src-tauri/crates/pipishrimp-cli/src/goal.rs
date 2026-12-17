//! `/goal` and `run --goal`: keep working until a natural-language condition holds.
//!
//! The agent judges itself: every turn must end with a verdict line, and the CLI sends the next
//! turn until the verdict says the goal is met (or it is blocked, or the turn budget is spent).
//! The judge is the working agent on purpose: it can run the check (tests, a file read) instead
//! of guessing from a transcript. `--accept` stays the hard gate for commands; a goal covers
//! what a command cannot express.

/// Turns a goal may take in total (the first one included) before the CLI stops and says so.
pub const MAX_TURNS: u32 = 20;

const VERDICT_RULE: &str = "Verify the goal with real evidence (run the check, read the file) \
instead of assuming it. End your reply with exactly one last line: `GOAL MET`, or \
`GOAL NOT MET: <what remains>`, or `GOAL BLOCKED: <what you need from the user>` (only when you \
cannot go on without them: credentials, a decision, something hard to undo).";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Met,
    NotMet(String),
    Blocked(String),
    /// The reply carried no verdict line.
    Missing,
}

/// The first turn. `task` is the user's own prompt (`run "<task>" --goal "<condition>"`); `/goal
/// <condition>` has none.
pub fn first_prompt(task: Option<&str>, goal: &str) -> String {
    let lead = match task {
        Some(t) if !t.trim().is_empty() => {
            format!("{}\n\nYou are done when this is true:", t.trim())
        }
        _ => "Work until this goal is fully met:".to_string(),
    };
    format!("{lead}\n\n{}\n\n{VERDICT_RULE}", goal.trim())
}

/// The turn that follows an unmet verdict.
pub fn continue_prompt(goal: &str, verdict: &Verdict) -> String {
    let status = match verdict {
        Verdict::NotMet(rest) if !rest.is_empty() => format!("Status you reported: {rest}\n"),
        Verdict::Missing => "Your last reply had no GOAL verdict line.\n".to_string(),
        _ => String::new(),
    };
    format!(
        "The goal is not met yet: {}\n{status}Keep working toward it. {VERDICT_RULE}",
        goal.trim()
    )
}

/// Read the verdict from the end of a reply. Only the last few lines count, so a quoted example
/// in the middle of the text cannot end the loop.
pub fn parse_verdict(reply: &str) -> Verdict {
    for line in reply.lines().rev().filter(|l| !l.trim().is_empty()).take(4) {
        let t = line
            .trim()
            .trim_matches(|c: char| matches!(c, '*' | '`' | '>' | '_' | ' ' | '"'));
        let upper = t.to_ascii_uppercase();
        let rest = |n: usize| {
            t.get(n..)
                .unwrap_or("")
                .trim_start_matches([':', '-', ' ', '*', '`'])
                .trim()
                .to_string()
        };
        if upper.starts_with("GOAL NOT MET") {
            return Verdict::NotMet(rest("GOAL NOT MET".len()));
        }
        if upper.starts_with("GOAL BLOCKED") {
            return Verdict::Blocked(rest("GOAL BLOCKED".len()));
        }
        if upper.starts_with("GOAL MET") {
            return Verdict::Met;
        }
    }
    Verdict::Missing
}

/// `reply` without its closing `GOAL MET` control line: the verdict is reported as the run's
/// status, so it is not part of the answer a script reads. Only the line that produced a met
/// verdict goes, and only as the last line; "goal met" anywhere else is part of the answer.
pub fn strip_met_line(reply: &str) -> String {
    if parse_verdict(reply) != Verdict::Met {
        return reply.to_string();
    }
    let lines: Vec<&str> = reply.lines().collect();
    // Only as the closing line: with text after it, it may well be quoted.
    let found = lines.iter().rposition(|l| !l.trim().is_empty());
    let Some(i) = found.filter(|i| {
        lines[*i]
            .trim()
            .trim_matches(|c: char| matches!(c, '*' | '`' | '>' | '_' | ' ' | '"' | '.' | '!'))
            .eq_ignore_ascii_case("GOAL MET")
    }) else {
        return reply.to_string();
    };
    let mut kept = lines;
    kept.remove(i);
    kept.join("\n").trim_end().to_string()
}

/// What the loop does after a turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Goal reached.
    Done,
    /// Send this prompt as the next turn.
    Continue(String),
    /// Stop: the agent needs the user.
    Blocked(String),
    /// Stop: the turn budget is spent.
    OutOfTurns,
}

/// `turns_done` counts the turns already finished, including the one that produced `reply`.
pub fn next_step(goal: &str, reply: &str, turns_done: u32) -> Step {
    match parse_verdict(reply) {
        Verdict::Met => Step::Done,
        Verdict::Blocked(why) => Step::Blocked(why),
        _ if turns_done >= MAX_TURNS => Step::OutOfTurns,
        v => Step::Continue(continue_prompt(goal, &v)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_is_read_from_the_last_lines() {
        assert_eq!(parse_verdict("done.\nGOAL MET"), Verdict::Met);
        assert_eq!(parse_verdict("done.\n**GOAL MET**\n"), Verdict::Met);
        assert_eq!(parse_verdict("x\n`GOAL MET`"), Verdict::Met);
        assert_eq!(
            parse_verdict("tests fail\nGOAL NOT MET: 2 tests still red"),
            Verdict::NotMet("2 tests still red".into())
        );
        assert_eq!(
            parse_verdict("goal not met - need more"),
            Verdict::NotMet("need more".into())
        );
        assert_eq!(
            parse_verdict("stuck\nGOAL BLOCKED: need the deploy key"),
            Verdict::Blocked("need the deploy key".into())
        );
        assert_eq!(parse_verdict("all good, finished"), Verdict::Missing);
        assert_eq!(parse_verdict(""), Verdict::Missing);
    }

    #[test]
    fn the_met_line_is_dropped_from_the_answer() {
        assert_eq!(strip_met_line("2 + 2 = 4.\n\nGOAL MET"), "2 + 2 = 4.");
        assert_eq!(strip_met_line("done\n**GOAL MET**\n"), "done");
        assert_eq!(strip_met_line("GOAL MET"), "");
        for keep in [
            "x\nGOAL NOT MET: tests red",
            "GOAL BLOCKED: key",
            "no verdict",
        ] {
            assert_eq!(strip_met_line(keep), keep);
        }
    }

    #[test]
    fn a_goal_met_line_that_is_part_of_the_answer_stays() {
        for keep in [
            "status.txt:\nunit: ok\ngoal met\ne2e: NOT RUN\nGOAL BLOCKED: need the prod key",
            "status.txt:\ngoal met\nGOAL NOT MET: e2e",
            "goal met\nand that was the file",
            "goal met\nGOAL MET, with notes",
        ] {
            assert_eq!(strip_met_line(keep), keep);
        }
        assert_eq!(strip_met_line("goal met\nx\nGOAL MET"), "goal met\nx");
    }

    #[test]
    fn a_quoted_verdict_earlier_in_the_reply_does_not_count() {
        let reply = "I will end with GOAL MET once done.\nGOAL MET is my last line only then.\n\
a\nb\nc\nd\nstill working";
        assert_eq!(parse_verdict(reply), Verdict::Missing);
        // "not met" must not be read as "met"
        assert_eq!(
            parse_verdict("GOAL NOT MET: x"),
            Verdict::NotMet("x".into())
        );
    }

    #[test]
    fn the_loop_continues_until_met_blocked_or_out_of_turns() {
        assert_eq!(next_step("g", "ok\nGOAL MET", 1), Step::Done);
        assert!(matches!(
            next_step("g", "GOAL BLOCKED: key", 1),
            Step::Blocked(w) if w == "key"
        ));
        match next_step("ship it", "GOAL NOT MET: tests red", 1) {
            Step::Continue(p) => {
                assert!(p.contains("ship it") && p.contains("tests red") && p.contains("GOAL MET"))
            }
            other => panic!("{other:?}"),
        }
        // No verdict line: keep going, and say so.
        match next_step("g", "I think it is fine", 3) {
            Step::Continue(p) => assert!(p.contains("no GOAL verdict line")),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            next_step("g", "GOAL NOT MET: x", MAX_TURNS),
            Step::OutOfTurns
        );
        // Done wins even on the last allowed turn.
        assert_eq!(next_step("g", "GOAL MET", MAX_TURNS), Step::Done);
    }

    #[test]
    fn the_first_prompt_carries_the_task_the_goal_and_the_rule() {
        let p = first_prompt(Some("add a --version flag"), "cargo test passes");
        assert!(p.starts_with("add a --version flag"));
        assert!(p.contains("cargo test passes") && p.contains("GOAL NOT MET"));
        let q = first_prompt(None, "all TODOs resolved");
        assert!(q.starts_with("Work until this goal"));
    }
}
