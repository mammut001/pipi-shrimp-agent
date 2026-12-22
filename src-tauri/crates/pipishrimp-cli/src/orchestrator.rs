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

/// The orchestrator settings to keep when the provider changes: a worker model that was only
/// suggested for the old provider (a Haiku id for anthropic) is dropped; one the user chose stays.
pub fn for_new_provider(s: Option<OrchestratorSettings>) -> Option<OrchestratorSettings> {
    s.map(|mut s| {
        if !s.worker_model_chosen {
            s.default_worker_model = None;
        }
        s
    })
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
    if let Some((agent, _)) = pipishrimp_core::external::parse_agent_model(model) {
        if !external_agent_usable(agent) {
            return Err(format!(
                "'{}' cannot run a worker: it has no verified unattended mode; usable: {}",
                agent.chars().take(40).collect::<String>(),
                usable_agents().join(", ")
            ));
        }
    }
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

/// The external agents that can run a worker (a verified unattended mode).
pub fn usable_agents() -> Vec<&'static str> {
    pipishrimp_core::external::KNOWN
        .iter()
        .filter(|k| k.unattended.is_some())
        .map(|k| k.binary)
        .collect()
}

pub fn external_agent_usable(name: &str) -> bool {
    usable_agents().contains(&name)
}

/// Model id as the user (or a provider list) gave it: trimmed, no whitespace or control
/// characters, at most 128 chars. `None` otherwise (ids from providers are untrusted text).
pub fn clean_model_id(id: &str) -> Option<String> {
    pipishrimp_runtime::models::clean_model_id(id)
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
    if !s.worker_profiles.is_empty() {
        out.push_str(&format!("\n{}", profiles_text(s)));
    }
    out
}

/// `/orchestrate profile ...`
#[derive(Debug, Clone, PartialEq)]
pub enum ProfileCmd {
    List,
    Add {
        name: String,
        role: String,
        model: Option<String>,
    },
    Rm(String),
    /// `model: None` removes the profile's own model (it inherits the role's).
    Model {
        name: String,
        model: Option<String>,
    },
    /// `agent: None` goes back to calling a model; `Some` runs that external coding agent instead.
    /// Not a typed command: the `/orchestrate` panel sends it when an agent is chosen for a profile.
    Agent {
        name: String,
        agent: Option<String>,
    },
    /// `text: None` removes the profile prompt.
    Prompt {
        name: String,
        text: Option<String>,
    },
    /// Unparsable: the usage text to show.
    Bad(String),
}

pub const PROFILE_USAGE: &str = "usage: /orchestrate profile list | add <name> <role> [model] | rm <name> | model <name> <model|none> | prompt <name> <text|none>";

fn split_word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    match s.find(char::is_whitespace) {
        Some(i) => (&s[..i], s[i..].trim_start()),
        None => (s, ""),
    }
}

fn is_none_word(s: &str) -> bool {
    matches!(s.to_lowercase().as_str(), "none" | "unset")
}

/// Parses what follows `/orchestrate profile`.
pub fn parse_profile(args: &str) -> ProfileCmd {
    let bad = || ProfileCmd::Bad(PROFILE_USAGE.to_string());
    let (sub, r) = split_word(args);
    let (name, r) = split_word(r);
    let name = name.to_string();
    match sub {
        "" | "list" | "ls" if name.is_empty() => ProfileCmd::List,
        "add" => {
            let (role, r) = split_word(r);
            let (model, extra) = split_word(r);
            if name.is_empty() || role.is_empty() || !extra.is_empty() {
                return bad();
            }
            ProfileCmd::Add {
                name,
                role: role.to_string(),
                model: (!model.is_empty()).then(|| model.to_string()),
            }
        }
        "rm" | "remove" | "delete" if !name.is_empty() && r.is_empty() => ProfileCmd::Rm(name),
        "model" => {
            let (model, extra) = split_word(r);
            if name.is_empty() || model.is_empty() || !extra.is_empty() {
                return bad();
            }
            ProfileCmd::Model {
                name,
                model: (!is_none_word(model)).then(|| model.to_string()),
            }
        }
        "prompt" if !name.is_empty() && !r.is_empty() => ProfileCmd::Prompt {
            name,
            text: (!is_none_word(r)).then(|| r.to_string()),
        },
        _ => bad(),
    }
}

fn parse_role(s: &str) -> Result<pipishrimp_protocol::AgentRole, String> {
    use pipishrimp_protocol::AgentRole::*;
    Ok(match s.to_lowercase().as_str() {
        "explore" => Explore,
        "code" => Code,
        "review" => Review,
        "general" => General,
        other => {
            return Err(format!(
                "unknown role '{}'; use {}",
                other.chars().take(40).collect::<String>(),
                ROLES.join(", ")
            ))
        }
    })
}

/// One line of a prompt for display: first line, control characters dropped, at most `max` chars.
fn gist(prompt: &str, max: usize) -> String {
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty());
    let clean: String = line
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if clean.chars().count() > max {
        format!("{}…", clean.chars().take(max - 1).collect::<String>())
    } else {
        clean
    }
}

/// Applies a profile command to `s` and returns the confirming notice. On an error `s` is
/// unchanged. Names, models and prompts go through the protocol's own validation.
pub fn apply_profile(s: &mut OrchestratorSettings, cmd: &ProfileCmd) -> Result<String, String> {
    use pipishrimp_protocol::{OrchestratorConfig, WorkerProfile};
    let mut next = s.clone();
    let known = |s: &OrchestratorSettings, n: &str| {
        if s.worker_profiles.contains_key(n) {
            return Ok(());
        }
        let names: Vec<&str> = s.worker_profiles.keys().map(String::as_str).collect();
        Err(format!(
            "unknown profile '{}'; profiles: {}",
            n.chars().take(40).collect::<String>(),
            if names.is_empty() {
                "(none)".into()
            } else {
                names.join(", ")
            }
        ))
    };
    let text = match cmd {
        ProfileCmd::List => return Ok(profiles_text(s)),
        ProfileCmd::Bad(u) => return Err(u.clone()),
        ProfileCmd::Add { name, role, model } => {
            if s.worker_profiles.contains_key(name) {
                return Err(format!(
                    "profile '{name}' exists (change it with model/prompt, or rm it first)"
                ));
            }
            let role = parse_role(role)?;
            let model = match model {
                Some(m) => Some(clean_model_id(m).ok_or("not a usable model id")?),
                None => None,
            };
            next.worker_profiles.insert(
                name.clone(),
                WorkerProfile {
                    role,
                    model,
                    prompt: None,
                    agent: None,
                },
            );
            format!("profile '{name}' added: the main agent can spawn it with profile={name}")
        }
        ProfileCmd::Rm(name) => {
            known(s, name)?;
            next.worker_profiles.remove(name);
            format!("profile '{name}' removed")
        }
        ProfileCmd::Model { name, model } => {
            known(s, name)?;
            let model = match model {
                Some(m) => Some(clean_model_id(m).ok_or("not a usable model id")?),
                None => None,
            };
            let said = model.clone().unwrap_or_else(|| "the role's model".into());
            if let Some(p) = next.worker_profiles.get_mut(name) {
                p.model = model;
            }
            format!("profile '{name}' uses {said}")
        }
        ProfileCmd::Agent { name, agent } => {
            known(s, name)?;
            if let Some(a) = agent {
                if !external_agent_usable(a) {
                    return Err(format!(
                        "'{}' cannot run a worker: it has no verified unattended mode; usable: {}",
                        a.chars().take(40).collect::<String>(),
                        usable_agents().join(", ")
                    ));
                }
            }
            if let Some(p) = next.worker_profiles.get_mut(name) {
                p.agent = agent.clone();
            }
            match agent {
                Some(a) => format!("profile '{name}' now runs the external agent {a}"),
                None => format!("profile '{name}' calls a model again"),
            }
        }
        ProfileCmd::Prompt { name, text } => {
            known(s, name)?;
            if let Some(p) = next.worker_profiles.get_mut(name) {
                p.prompt = text.clone();
            }
            match text {
                Some(t) => format!("profile '{name}' prompt set: {}", gist(t, 60)),
                None => format!("profile '{name}' prompt removed"),
            }
        }
    };
    OrchestratorConfig {
        worker_profiles: next.worker_profiles.clone(),
        ..Default::default()
    }
    .validate()?;
    *s = next;
    Ok(text)
}

/// Status lines of the profiles (a hint when there are none).
pub fn profiles_text(s: &OrchestratorSettings) -> String {
    if s.worker_profiles.is_empty() {
        return "  no worker profiles (add one: /orchestrate profile add <name> <role> [model])"
            .into();
    }
    s.worker_profiles
        .iter()
        .map(|(name, p)| {
            let model = p.model.as_deref().unwrap_or("role's model");
            let prompt = p
                .prompt
                .as_deref()
                .map(|t| format!(", \"{}\"", gist(t, 50)))
                .unwrap_or_default();
            let who = match &p.agent {
                Some(a) => format!("external agent {a}"),
                None => model.to_string(),
            };
            format!(
                "  profile {name}: {}, {who}{prompt}",
                crate::tui::agents::role_name(p.role)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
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

/// [`run_config`] from the saved config, for a run on `provider_id`. With another provider than
/// the saved one, the models that belong to the saved one are left out; with `--model`
/// (`model_given`) the saved main-agent model is, so the flag takes effect. Nothing is saved.
pub fn run_config_for(
    cfg: Option<&crate::onboarding::config::Config>,
    provider_id: &str,
    model_given: bool,
    flag: bool,
    worker_model: Option<&str>,
) -> Option<pipishrimp_protocol::OrchestratorConfig> {
    let switched = cfg.and_then(|c| c.provider.as_deref()) != Some(provider_id);
    let mut saved = cfg.and_then(|c| c.orchestrator.clone());
    if switched {
        saved = for_new_provider(saved);
    }
    if switched || model_given {
        if let Some(s) = saved.as_mut() {
            s.orchestrator_model = None;
        }
    }
    run_config(saved.as_ref(), flag, worker_model)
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
    fn a_run_on_another_provider_or_model_drops_what_does_not_apply() {
        let mut cfg = crate::onboarding::config::Config {
            provider: Some("anthropic".into()),
            orchestrator: Some(OrchestratorSettings {
                enabled: true,
                orchestrator_model: Some("main-m".into()),
                default_worker_model: Some("haiku-s".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let run = |cfg: &crate::onboarding::config::Config, provider, model_given, worker| {
            run_config_for(Some(cfg), provider, model_given, false, worker).unwrap()
        };
        let same = run(&cfg, "anthropic", false, None);
        assert_eq!(same.orchestrator_model.as_deref(), Some("main-m"));
        assert_eq!(same.default_worker_model.as_deref(), Some("haiku-s"));
        let model = run(&cfg, "anthropic", true, None);
        assert_eq!(model.orchestrator_model, None);
        assert_eq!(model.default_worker_model.as_deref(), Some("haiku-s"));
        let other = run(&cfg, "deepseek", false, None);
        assert_eq!(other.orchestrator_model, None);
        assert_eq!(other.default_worker_model, None);
        let flag = run(&cfg, "deepseek", false, Some("w"));
        assert_eq!(flag.default_worker_model.as_deref(), Some("w"));
        // A worker model the user chose stays.
        cfg.orchestrator.as_mut().unwrap().worker_model_chosen = true;
        let chosen = run(&cfg, "deepseek", false, None);
        assert_eq!(chosen.default_worker_model.as_deref(), Some("haiku-s"));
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

    fn add(name: &str, role: &str, model: Option<&str>) -> ProfileCmd {
        ProfileCmd::Add {
            name: name.into(),
            role: role.into(),
            model: model.map(str::to_string),
        }
    }

    #[test]
    fn profile_commands_parse() {
        assert_eq!(parse_profile(""), ProfileCmd::List);
        assert_eq!(parse_profile(" list "), ProfileCmd::List);
        assert_eq!(
            parse_profile("add tester review"),
            add("tester", "review", None)
        );
        assert_eq!(
            parse_profile("add runner code  m-1 "),
            add("runner", "code", Some("m-1"))
        );
        assert_eq!(parse_profile("rm tester"), ProfileCmd::Rm("tester".into()));
        assert_eq!(
            parse_profile("model tester m-2"),
            ProfileCmd::Model {
                name: "tester".into(),
                model: Some("m-2".into())
            }
        );
        assert_eq!(
            parse_profile("model tester NONE"),
            ProfileCmd::Model {
                name: "tester".into(),
                model: None
            }
        );
        // the prompt keeps its spaces; `none` clears it
        assert_eq!(
            parse_profile("prompt tester run   the tests, then report"),
            ProfileCmd::Prompt {
                name: "tester".into(),
                text: Some("run   the tests, then report".into())
            }
        );
        assert_eq!(
            parse_profile("prompt tester none"),
            ProfileCmd::Prompt {
                name: "tester".into(),
                text: None
            }
        );
        for bad in [
            "add",
            "add tester",
            "add a b c d",
            "rm",
            "rm a b",
            "model a",
            "model a b c",
            "prompt a",
            "prompt",
            "frobnicate",
            "list extra",
        ] {
            assert!(
                matches!(parse_profile(bad), ProfileCmd::Bad(u) if u.starts_with("usage: /orchestrate profile")),
                "{bad}"
            );
        }
    }

    #[test]
    fn profile_edits_follow_the_protocol_rules_and_leave_settings_alone_on_error() {
        let mut s = OrchestratorSettings::default();
        assert!(apply_profile(&mut s, &add("tester", "REVIEW", Some("m-1")))
            .unwrap()
            .contains("profile=tester"));
        let p = &s.worker_profiles["tester"];
        assert_eq!(p.role, pipishrimp_protocol::AgentRole::Review);
        assert_eq!(p.model.as_deref(), Some("m-1"));
        let before = s.clone();
        for (cmd, want) in [
            (add("tester", "code", None), "exists"),
            (add("Bad", "code", None), "invalid name"),
            (add("1x", "code", None), "invalid name"),
            (add("has space", "code", None), "invalid name"),
            (add(&"a".repeat(25), "code", None), "invalid name"),
            (add("explore", "code", None), "clashes with a role"),
            (add("x", "wizard", None), "unknown role"),
            (add("x", "code", Some("bad model")), "not a usable model"),
            (ProfileCmd::Rm("nope".into()), "profiles: tester"),
            (
                ProfileCmd::Model {
                    name: "nope".into(),
                    model: None,
                },
                "unknown profile",
            ),
            (
                ProfileCmd::Prompt {
                    name: "tester".into(),
                    text: Some("x".repeat(2001)),
                },
                "at most 2000",
            ),
            (
                ProfileCmd::Prompt {
                    name: "tester".into(),
                    text: Some("a\0b".into()),
                },
                "no NUL",
            ),
        ] {
            let e = apply_profile(&mut s, &cmd).unwrap_err();
            assert!(e.contains(want), "{cmd:?}: {e}");
            assert_eq!(s, before, "{cmd:?} must not change anything");
        }
        // at most 12 profiles
        for i in 0..11 {
            apply_profile(&mut s, &add(&format!("w{i}"), "code", None)).unwrap();
        }
        assert_eq!(s.worker_profiles.len(), 12);
        assert!(apply_profile(&mut s, &add("w99", "code", None))
            .unwrap_err()
            .contains("at most 12"));
        // model / prompt edits and removal
        apply_profile(
            &mut s,
            &ProfileCmd::Model {
                name: "tester".into(),
                model: None,
            },
        )
        .unwrap();
        assert_eq!(s.worker_profiles["tester"].model, None);
        apply_profile(
            &mut s,
            &ProfileCmd::Prompt {
                name: "tester".into(),
                text: Some("run the tests".into()),
            },
        )
        .unwrap();
        assert_eq!(
            s.worker_profiles["tester"].prompt.as_deref(),
            Some("run the tests")
        );
        apply_profile(&mut s, &ProfileCmd::Rm("tester".into())).unwrap();
        assert!(!s.worker_profiles.contains_key("tester"));
    }

    #[test]
    fn status_lists_profiles_with_role_model_and_prompt_gist() {
        let mut s = OrchestratorSettings::default();
        assert!(choices_text(&s, None).contains("worker model:"));
        assert!(!choices_text(&s, None).contains("profile"));
        assert!(profiles_text(&s).contains("/orchestrate profile add"));
        apply_profile(&mut s, &add("tester", "review", Some("m-1"))).unwrap();
        apply_profile(&mut s, &add("runner", "code", None)).unwrap();
        apply_profile(
            &mut s,
            &ProfileCmd::Prompt {
                name: "tester".into(),
                text: Some(format!(
                    "\u{1b}[31mrun the tests\nsecond line {}",
                    "z".repeat(100)
                )),
            },
        )
        .unwrap();
        let t = choices_text(&s, None);
        assert!(t.contains("profile runner: code, role's model"), "{t}");
        assert!(
            t.contains("profile tester: review, m-1, \"[31mrun the tests\""),
            "{t}"
        );
        assert!(!t.contains('\u{1b}') && !t.contains("second line"), "{t}");
        // a long single line is clipped
        apply_profile(
            &mut s,
            &ProfileCmd::Prompt {
                name: "runner".into(),
                text: Some("y".repeat(300)),
            },
        )
        .unwrap();
        assert!(profiles_text(&s).contains("yyy…\""));
    }

    #[test]
    fn a_profile_can_be_pointed_at_an_external_agent_and_back() {
        let mut s = OrchestratorSettings::default();
        apply_profile(&mut s, &parse_profile("add helper code")).unwrap();
        let said = apply_profile(
            &mut s,
            &ProfileCmd::Agent {
                name: "helper".into(),
                agent: Some("claude".into()),
            },
        )
        .unwrap();
        assert!(said.contains("external agent claude"));
        assert_eq!(s.worker_profiles["helper"].agent.as_deref(), Some("claude"));
        assert!(profiles_text(&s).contains("external agent claude"));
        // an agent with no verified unattended mode is refused, and nothing changes
        let e = apply_profile(
            &mut s,
            &ProfileCmd::Agent {
                name: "helper".into(),
                agent: Some("opencode".into()),
            },
        )
        .unwrap_err();
        assert!(e.contains("no verified unattended mode"), "{e}");
        assert_eq!(s.worker_profiles["helper"].agent.as_deref(), Some("claude"));
        // any role can use one (the handoff says what it changed and where)
        apply_profile(&mut s, &parse_profile("add scout explore")).unwrap();
        assert!(apply_profile(
            &mut s,
            &ProfileCmd::Agent {
                name: "scout".into(),
                agent: Some("claude".into())
            }
        )
        .is_ok());
        apply_profile(
            &mut s,
            &ProfileCmd::Agent {
                name: "helper".into(),
                agent: None,
            },
        )
        .unwrap();
        assert_eq!(s.worker_profiles["helper"].agent, None);
        // there is no typed command for it: the panel is where an agent is chosen
        assert!(matches!(
            parse_profile("agent helper claude"),
            ProfileCmd::Bad(_)
        ));
        assert!(!PROFILE_USAGE.contains("agent"));
    }
}
