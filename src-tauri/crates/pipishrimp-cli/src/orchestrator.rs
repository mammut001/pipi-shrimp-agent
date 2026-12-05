//! Orchestrator settings helpers shared by the TUI, `run` and `config`.

use std::io::Write;

use crate::onboarding::config::OrchestratorSettings;

pub const ROLES: [&str; 4] = ["explore", "code", "review", "general"];

/// Default worker model to suggest when orchestrator mode is switched on.
///
/// Only for the `anthropic` provider: the cheapest-looking id of the live model list, i.e. the
/// first one (the list is newest first) whose id mentions `haiku`. `None` when the list has no
/// such model: the core then falls back to the orchestrator model. Nothing is hard-coded, so a
/// retired model can never be suggested unless the provider still lists it.
pub fn suggest_worker_model(provider_id: &str, live_models: &[String]) -> Option<String> {
    if provider_id != "anthropic" {
        return None;
    }
    live_models
        .iter()
        .find(|m| m.to_lowercase().contains("haiku"))
        .cloned()
}

/// Sets `default_worker_model` from `suggest_worker_model` unless one is already configured.
/// Returns the suggestion that was applied.
pub fn apply_suggestion(
    s: &mut OrchestratorSettings,
    provider_id: &str,
    live_models: &[String],
) -> Option<String> {
    if s.default_worker_model.is_some() || s.worker_model_chosen {
        return None;
    }
    let m = suggest_worker_model(provider_id, live_models)?;
    s.default_worker_model = Some(m.clone());
    Some(m)
}

/// `role` is `default` or one of [`ROLES`]. An empty / `none` / `unset` model removes the entry.
pub fn set_worker_model(
    s: &mut OrchestratorSettings,
    role: &str,
    model: &str,
) -> Result<(), String> {
    let role = role.trim().to_lowercase();
    let model = model.trim();
    let clear = matches!(model.to_lowercase().as_str(), "" | "none" | "unset");
    match role.as_str() {
        "default" => {
            s.default_worker_model = (!clear).then(|| model.to_string());
            s.worker_model_chosen = !clear;
        }
        r if ROLES.contains(&r) => {
            if clear {
                s.worker_models.remove(r);
            } else {
                s.worker_models.insert(r.to_string(), model.to_string());
            }
        }
        other => {
            return Err(format!(
                "unknown role '{other}'; use default, {}",
                ROLES.join(", ")
            ));
        }
    }
    Ok(())
}

/// Model id as the user (or a provider list) gave it: trimmed, no whitespace or control
/// characters, at most 128 chars. `None` otherwise (ids from providers are untrusted text).
pub fn clean_model_id(id: &str) -> Option<String> {
    let id = id.trim();
    let ok = !id.is_empty()
        && id.chars().count() <= 128
        && !id.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then(|| id.to_string())
}

/// The saved `[orchestrator]` settings (defaults when none are saved).
pub fn saved() -> OrchestratorSettings {
    crate::onboarding::config::load()
        .ok()
        .flatten()
        .and_then(|c| c.orchestrator)
        .unwrap_or_default()
}

/// `/orchestrate main <id>`: the orchestrator (main agent) model. Empty / `none` / `unset` goes
/// back to the session model.
pub fn set_main_model(s: &mut OrchestratorSettings, model: &str) {
    let m = model.trim();
    let clear = matches!(m.to_lowercase().as_str(), "" | "none" | "unset");
    s.orchestrator_model = (!clear).then(|| m.to_string());
}

/// Applies `/orchestrate main|worker <id>` to `s`; the returned text is the confirming notice.
pub fn choose_model(
    s: &mut OrchestratorSettings,
    worker: bool,
    id: &str,
) -> Result<String, String> {
    let id = clean_model_id(id).ok_or("not a usable model id (no spaces or control characters)")?;
    if worker {
        set_worker_model(s, "default", &id)?;
        Ok(format!("worker (sub-agent) model set to {id}"))
    } else {
        set_main_model(s, &id);
        Ok(format!("main agent model set to {id}"))
    }
}

/// Status lines for `/orchestrate`: the main and worker models and where each came from.
pub fn choices_text(s: &OrchestratorSettings, session_model: Option<&str>) -> String {
    let main = match &s.orchestrator_model {
        Some(m) => format!("{m} (your choice)"),
        None => format!(
            "{} (the session model; change with /orchestrate main)",
            session_model.unwrap_or("default")
        ),
    };
    let worker = match (&s.default_worker_model, s.worker_chosen()) {
        (Some(m), true) => format!("{m} (your choice)"),
        (Some(m), false) => format!("{m} (suggested default; change with /orchestrate worker)"),
        (None, _) => "the main model (change with /orchestrate worker)".to_string(),
    };
    let mut out = format!("  main agent model: {main}\n  worker model:     {worker}");
    for (role, m) in &s.worker_models {
        out.push_str(&format!("\n  worker {role}: {m} (your choice)"));
    }
    out
}

/// The one-time invitation shown when orchestrator mode is switched on before the user ever chose
/// a worker model. Returns the text once and records that in `s` (the caller saves it).
pub fn take_worker_hint(s: &mut OrchestratorSettings) -> Option<String> {
    if s.worker_chosen() || s.worker_hint_shown {
        return None;
    }
    s.worker_hint_shown = true;
    let now = match &s.default_worker_model {
        Some(m) => format!("Workers will use {m} (suggested)"),
        None => "Workers will use the main model".to_string(),
    };
    Some(format!(
        "tip: you can pick your own sub-agent model. {now}. Type /orchestrate worker to choose \
         from the models your key can use (Enter picks, Esc skips), or ignore this to keep it."
    ))
}

/// Orchestrator config for `run`: on with `--orchestrate` or a saved `enabled = true`;
/// `--worker-model` overrides the saved default worker model. `None` = not orchestrating.
pub fn run_config(
    saved: Option<&OrchestratorSettings>,
    flag: bool,
    worker_model: Option<&str>,
) -> Option<pipishrimp_protocol::OrchestratorConfig> {
    if !flag && !saved.is_some_and(|s| s.enabled) {
        return None;
    }
    let mut c = saved
        .map(OrchestratorSettings::to_protocol)
        .unwrap_or_default();
    c.enabled = true;
    if let Some(m) = worker_model.map(str::trim).filter(|m| !m.is_empty()) {
        c.default_worker_model = Some(m.to_string());
    }
    Some(c)
}

/// The `orchestrator:` block of `config show`.
pub fn write_block(s: Option<&OrchestratorSettings>, out: &mut dyn Write) {
    let on = s.is_some_and(|s| s.enabled);
    let _ = writeln!(out, "orchestrator: {}", if on { "on" } else { "off" });
    let Some(s) = s else { return };
    let or = |v: &Option<String>, d: &str| v.clone().unwrap_or_else(|| d.to_string());
    let _ = writeln!(
        out,
        "  orchestrator model:   {}",
        or(&s.orchestrator_model, "(the session model)")
    );
    let _ = writeln!(
        out,
        "  default worker model: {}",
        or(&s.default_worker_model, "(the orchestrator model)")
    );
    if !s.worker_models.is_empty() {
        let list: Vec<String> = s
            .worker_models
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let _ = writeln!(out, "  worker models:        {}", list.join(", "));
    }
    if let Some(n) = s.max_concurrent {
        let _ = writeln!(out, "  max concurrent:       {n}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn suggests_the_first_haiku_for_anthropic_only() {
        let live = l(&[
            "claude-opus-9",
            "claude-haiku-9-1",
            "claude-sonnet-9",
            "claude-haiku-8",
        ]);
        assert_eq!(
            suggest_worker_model("anthropic", &live).as_deref(),
            Some("claude-haiku-9-1")
        );
        assert_eq!(suggest_worker_model("openai", &live), None);
        assert_eq!(
            suggest_worker_model("anthropic", &l(&["claude-opus-9", "claude-sonnet-9"])),
            None
        );
        assert_eq!(suggest_worker_model("anthropic", &[]), None);
        assert_eq!(
            suggest_worker_model("anthropic", &l(&["Claude-HAIKU-x"])).as_deref(),
            Some("Claude-HAIKU-x")
        );
    }

    #[test]
    fn suggestion_never_overrides_a_configured_model() {
        let live = l(&["claude-haiku-9"]);
        let mut s = OrchestratorSettings::default();
        assert_eq!(
            apply_suggestion(&mut s, "anthropic", &live).as_deref(),
            Some("claude-haiku-9")
        );
        assert_eq!(s.default_worker_model.as_deref(), Some("claude-haiku-9"));
        s.default_worker_model = Some("mine".into());
        assert_eq!(apply_suggestion(&mut s, "anthropic", &live), None);
        assert_eq!(s.default_worker_model.as_deref(), Some("mine"));
    }

    #[test]
    fn worker_model_setting() {
        let mut s = OrchestratorSettings::default();
        set_worker_model(&mut s, "default", "m0").unwrap();
        set_worker_model(&mut s, "Explore", "m1").unwrap();
        assert_eq!(s.default_worker_model.as_deref(), Some("m0"));
        assert_eq!(
            s.worker_models.get("explore").map(String::as_str),
            Some("m1")
        );
        set_worker_model(&mut s, "explore", "none").unwrap();
        assert!(s.worker_models.is_empty());
        assert!(set_worker_model(&mut s, "boss", "m")
            .unwrap_err()
            .contains("unknown role"));
    }

    #[test]
    fn main_model_choices_and_hint() {
        let mut s = OrchestratorSettings::default();
        let t = choices_text(&s, Some("sess-1"));
        assert!(
            t.contains("sess-1 (the session model") && t.contains("the main model"),
            "{t}"
        );
        // The suggested default is not a user choice; the hint names it once.
        apply_suggestion(&mut s, "anthropic", &l(&["claude-haiku-9"]));
        assert!(choices_text(&s, None).contains("claude-haiku-9 (suggested default"));
        let hint = take_worker_hint(&mut s).unwrap();
        assert!(hint.contains("claude-haiku-9") && hint.contains("/orchestrate worker"));
        assert!(s.worker_hint_shown);
        assert_eq!(take_worker_hint(&mut s), None, "shown only once");
        // A user choice: marked, shown as such, and never hinted.
        let mut c = OrchestratorSettings::default();
        set_worker_model(&mut c, "default", "mine").unwrap();
        set_main_model(&mut c, "big");
        assert!(c.worker_chosen() && c.orchestrator_model.as_deref() == Some("big"));
        let t = choices_text(&c, None);
        assert!(
            t.contains("big (your choice)") && t.contains("mine (your choice)"),
            "{t}"
        );
        assert_eq!(take_worker_hint(&mut c), None);
        set_main_model(&mut c, "none");
        assert_eq!(c.orchestrator_model, None);
        set_worker_model(&mut c, "default", "none").unwrap();
        assert!(!c.worker_chosen());
    }

    #[test]
    fn choose_model_applies_per_role() {
        let mut s = OrchestratorSettings::default();
        let n = choose_model(&mut s, true, " w-1 ").unwrap();
        assert!(n.contains("worker") && n.contains("w-1"), "{n}");
        let n = choose_model(&mut s, false, "m-1").unwrap();
        assert!(n.contains("main") && n.contains("m-1"), "{n}");
        assert_eq!(s.default_worker_model.as_deref(), Some("w-1"));
        assert_eq!(s.orchestrator_model.as_deref(), Some("m-1"));
        assert!(s.worker_model_chosen);
        assert!(choose_model(&mut s, true, "bad id").is_err());
        assert_eq!(s.default_worker_model.as_deref(), Some("w-1"));
    }

    #[test]
    fn model_ids_are_scrubbed() {
        assert_eq!(
            clean_model_id("  claude-x-1 ").as_deref(),
            Some("claude-x-1")
        );
        assert_eq!(clean_model_id("a b"), None);
        assert_eq!(clean_model_id("a\u{1b}[31m"), None);
        assert_eq!(clean_model_id(""), None);
        assert_eq!(clean_model_id(&"m".repeat(129)), None);
    }

    #[test]
    fn run_config_rules() {
        assert_eq!(run_config(None, false, None), None);
        assert_eq!(
            run_config(Some(&OrchestratorSettings::default()), false, Some("m")),
            None
        );
        let c = run_config(None, true, Some(" cheap ")).unwrap();
        assert!(c.enabled && c.default_worker_model.as_deref() == Some("cheap"));
        let mut saved = OrchestratorSettings {
            enabled: true,
            ..Default::default()
        };
        saved.default_worker_model = Some("saved".into());
        saved.max_concurrent = Some(2);
        let c = run_config(Some(&saved), false, None).unwrap();
        assert!(
            c.enabled
                && c.max_concurrent == 2
                && c.default_worker_model.as_deref() == Some("saved")
        );
        let c = run_config(Some(&saved), true, Some("flag")).unwrap();
        assert_eq!(c.default_worker_model.as_deref(), Some("flag"));
    }

    #[test]
    fn block_output() {
        let mut out = Vec::new();
        write_block(None, &mut out);
        assert_eq!(String::from_utf8(out).unwrap(), "orchestrator: off\n");
        let mut s = OrchestratorSettings {
            enabled: true,
            max_concurrent: Some(3),
            ..Default::default()
        };
        set_worker_model(&mut s, "code", "c").unwrap();
        let mut out = Vec::new();
        write_block(Some(&s), &mut out);
        let t = String::from_utf8(out).unwrap();
        assert!(
            t.starts_with("orchestrator: on\n")
                && t.contains("code=c")
                && t.contains("max concurrent:       3"),
            "{t}"
        );
    }
}
