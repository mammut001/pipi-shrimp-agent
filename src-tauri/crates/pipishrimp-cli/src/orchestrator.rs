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
    if s.default_worker_model.is_some() {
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
        "default" => s.default_worker_model = (!clear).then(|| model.to_string()),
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
