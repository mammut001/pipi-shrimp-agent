//! "Offer to download when needed": the state machine behind
//! `/review comes from the "docs-skills" plugin (not installed). Install it? [y/N]`.
//!
//! Pure state (no I/O): keys and task results go in, [`OfferEffect`]s come out; the app loop
//! performs the effects (background fetch/install through a [`PluginInstaller`], persisting a
//! dismissal, reloading plugins).
//!
//! Flow: unknown `/cmd` matches an uninstalled plugin's hint -> offer line (`Ask`) -> `y` fetches
//! the index entry in the background (`Fetching`) -> consent summary and a SECOND question
//! (`Consent`) -> `y` downloads and installs in the background (`Installing`) -> plugins reload and
//! the original input runs again. `n`/Esc/Enter at the first question records a dismissal; nothing
//! is ever fetched before the first `y`, nothing installed before the second.

use std::sync::Arc;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use std::time::Instant;
use tokio::sync::mpsc::UnboundedSender;

use super::state::{Action, ChatState};
use crate::plugin_net::{OfferPlan, PluginInstaller};
use pipishrimp_plugins::suggest::{self, SuggestCtx};

#[derive(Debug, Clone, PartialEq)]
pub enum OfferPhase {
    /// Waiting for the first y/N.
    Ask,
    /// Background fetch of the index entry.
    Fetching,
    /// Consent summary shown, waiting for the second y/N.
    Consent(OfferPlan),
    /// Background download + install.
    Installing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Offer {
    pub plugin: String,
    /// The command word without the slash (`review`).
    pub command: String,
    /// The text the user typed; re-run once the plugin is installed.
    pub input: String,
    pub phase: OfferPhase,
    /// When the question now showing (the first y/N or the consent) appeared: keys that were
    /// already on their way (typed text, a held key) must not answer it.
    pub since: Instant,
}

/// What the app loop must do.
#[derive(Debug, Clone, PartialEq)]
pub enum OfferEffect {
    None,
    /// Fetch the index entry (network, background).
    Fetch {
        plugin: String,
    },
    /// Download and install (network, background).
    Install(OfferPlan),
    /// Remember "no" in `plugins.toml`.
    Dismiss {
        plugin: String,
    },
    /// The plugin is installed: reload plugins and catalog, then run `input` again.
    Installed {
        input: String,
    },
}

/// What to do with the original input once its plugin is installed.
#[derive(Debug, Clone, PartialEq)]
pub enum AfterInstall {
    /// Send `prompt` as a normal turn (the transcript shows what the user typed).
    Run { notice: String, prompt: String },
    /// A turn is running: tell the user to run the command again.
    Busy(String),
    /// The plugin does not provide the command after all.
    Missing(String),
}

/// Results of the background tasks.
#[derive(Debug, Clone, PartialEq)]
pub enum OfferEvent {
    Planned(Result<OfferPlan, String>),
    Installed(Result<String, String>),
}

impl ChatState {
    /// An unknown slash command that matches an uninstalled, undismissed, not yet offered plugin
    /// starts an offer and returns true (the caller then does not print "unknown command").
    pub fn offer_for_unknown(&mut self, input: &str, ctx: &SuggestCtx) -> bool {
        if self.offer.is_some() {
            return false;
        }
        let mut ctx = ctx.clone();
        ctx.offered.extend(self.offered.iter().cloned());
        let Some(h) = suggest::match_command(input, suggest::embedded(), &ctx) else {
            return false;
        };
        let Some(command) = suggest::command_word(input) else {
            return false;
        };
        let plugin = h.name.clone();
        self.notice(suggest::offer_line(&command, &plugin));
        self.offered.insert(plugin.clone());
        self.offer = Some(Offer {
            plugin,
            command,
            input: input.trim().to_string(),
            phase: OfferPhase::Ask,
            since: Instant::now(),
        });
        true
    }

    /// True while a y/N answer is expected (keys are captured).
    pub fn offer_awaiting(&self) -> bool {
        matches!(
            self.offer.as_ref().map(|o| &o.phase),
            Some(OfferPhase::Ask | OfferPhase::Consent(_))
        )
    }

    /// Key press while an answer is expected. Anything but y/n/Esc/Enter is ignored.
    pub fn offer_key(&mut self, key: KeyEvent) -> Action {
        // The same protection as the tool permission prompt: a held key and keys typed just before the
        // question appeared answer nothing (an install, or a permanent "no").
        if key.kind == KeyEventKind::Repeat
            || self
                .offer
                .as_ref()
                .is_some_and(|o| o.since.elapsed() < self.prompt_grace)
        {
            return Action::None;
        }
        let yes = matches!(key.code, KeyCode::Char('y' | 'Y'));
        let no = matches!(
            key.code,
            KeyCode::Char('n' | 'N') | KeyCode::Esc | KeyCode::Enter
        );
        if !yes && !no {
            return Action::None;
        }
        let Some(o) = self.offer.as_mut() else {
            return Action::None;
        };
        let effect = match (&o.phase, yes) {
            (OfferPhase::Ask, true) => {
                o.phase = OfferPhase::Fetching;
                let plugin = o.plugin.clone();
                self.notice(format!("fetching the plugin index for \"{plugin}\"…"));
                OfferEffect::Fetch { plugin }
            }
            (OfferPhase::Ask, false) => {
                let plugin = o.plugin.clone();
                self.offer = None;
                self.notice(format!(
                    "ok, won't ask about \"{plugin}\" again (install it any time with `pipishrimp plugin install {plugin}`)"
                ));
                OfferEffect::Dismiss { plugin }
            }
            (OfferPhase::Consent(plan), true) => {
                let plan = plan.clone();
                o.phase = OfferPhase::Installing;
                self.notice(format!(
                    "downloading and installing \"{}\" {}…",
                    plan.plugin, plan.version
                ));
                OfferEffect::Install(plan)
            }
            (OfferPhase::Consent(plan), false) => {
                let plugin = plan.plugin.clone();
                self.offer = None;
                self.notice(format!("cancelled; \"{plugin}\" was not installed"));
                OfferEffect::None
            }
            _ => OfferEffect::None,
        };
        Action::Offer(effect)
    }

    /// A background task finished.
    pub fn offer_event(&mut self, ev: OfferEvent) -> OfferEffect {
        let Some(o) = self.offer.as_mut() else {
            return OfferEffect::None;
        };
        match (ev, &o.phase) {
            (OfferEvent::Planned(Ok(plan)), OfferPhase::Fetching) => {
                let mut text = plan.summary.trim_end().to_string();
                text.push_str(&format!(
                    "\nInstall \"{}\" {}? It will be downloaded and added to your plugins. [y/N]",
                    plan.plugin, plan.version
                ));
                o.phase = OfferPhase::Consent(plan);
                o.since = Instant::now();
                self.notice(text);
                OfferEffect::None
            }
            (OfferEvent::Planned(Err(e)), OfferPhase::Fetching) => {
                let plugin = o.plugin.clone();
                self.offer = None;
                self.notice(format!(
                    "could not offer \"{plugin}\": {} (try `pipishrimp plugin install {plugin}`)",
                    one_line(&e)
                ));
                OfferEffect::None
            }
            (OfferEvent::Installed(Ok(msg)), OfferPhase::Installing) => {
                let input = o.input.clone();
                self.offer = None;
                self.notice(format!("{msg}; loading it now"));
                OfferEffect::Installed { input }
            }
            (OfferEvent::Installed(Err(e)), OfferPhase::Installing) => {
                let plugin = o.plugin.clone();
                self.offer = None;
                self.notice(format!(
                    "could not install \"{plugin}\": {} (nothing was changed)",
                    one_line(&e)
                ));
                OfferEffect::None
            }
            _ => OfferEffect::None, // stale result (offer cancelled or restarted)
        }
    }

    /// The plugin is installed: adopt the freshly loaded registry, extend the autocomplete catalog
    /// (the next turn's system prompt picks up the skills block) and expand `input`.
    pub fn after_install(
        &mut self,
        registry: pipishrimp_plugins::PluginRegistry,
        input: &str,
    ) -> AfterInstall {
        self.context.set_plugins(registry);
        // The plugin's own entries replace its "not installed yet" ones.
        let mut entries = crate::plugin_cmds::tui_command_entries(self.context.plugins());
        entries.extend(crate::plugin_cmds::tui_installable_entries());
        self.catalog.reset_plugin_entries(entries);
        let word = input.split_whitespace().next().unwrap_or(input).to_string();
        match self.context.plugins().expand_command(input) {
            Some(exp) if !self.busy => AfterInstall::Run {
                notice: exp.notice,
                prompt: exp.prompt,
            },
            Some(_) => AfterInstall::Busy(word),
            None => AfterInstall::Missing(word),
        }
    }

    /// Text for the bar above the input while an answer is expected.
    pub fn offer_bar(&self) -> Option<(String, &'static str)> {
        let o = self.offer.as_ref()?;
        match &o.phase {
            OfferPhase::Ask => Some((
                format!("Install the \"{}\" plugin to get /{}?", o.plugin, o.command),
                "y: fetch details   n / Esc / Enter: no, don't ask again",
            )),
            OfferPhase::Consent(p) => Some((
                format!(
                    "Install \"{}\" {} with the permissions above?",
                    p.plugin, p.version
                ),
                "y: download and install   n / Esc / Enter: cancel",
            )),
            _ => None,
        }
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Perform the network effects in background tasks; results arrive on `tx`. Never blocks.
pub fn spawn_effect(
    effect: &OfferEffect,
    installer: &Arc<dyn PluginInstaller>,
    tx: &UnboundedSender<OfferEvent>,
) {
    match effect {
        OfferEffect::Fetch { plugin } => {
            let (inst, tx, plugin) = (installer.clone(), tx.clone(), plugin.clone());
            tokio::spawn(async move {
                let _ = tx.send(OfferEvent::Planned(inst.prepare(&plugin).await));
            });
        }
        OfferEffect::Install(plan) => {
            let (inst, tx, plan) = (installer.clone(), tx.clone(), plan.clone());
            tokio::spawn(async move {
                let _ = tx.send(OfferEvent::Installed(inst.install(plan).await));
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_net::BoxFut;
    use ratatui::crossterm::event::KeyModifiers;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::mpsc::unbounded_channel;

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }

    struct Fake {
        prepared: AtomicUsize,
        installed: AtomicUsize,
        fail_prepare: bool,
        fail_install: bool,
    }

    impl Fake {
        fn new() -> Arc<Fake> {
            Arc::new(Fake {
                prepared: AtomicUsize::new(0),
                installed: AtomicUsize::new(0),
                fail_prepare: false,
                fail_install: false,
            })
        }
    }

    impl PluginInstaller for Fake {
        fn prepare(&self, plugin: &str) -> BoxFut<Result<OfferPlan, String>> {
            self.prepared.fetch_add(1, Ordering::SeqCst);
            let (plugin, fail) = (plugin.to_string(), self.fail_prepare);
            Box::pin(async move {
                if fail {
                    return Err("the registry is\nnot published yet".into());
                }
                Ok(OfferPlan {
                    summary: format!(
                        "Install plugin \"{plugin}\" 1.0.0\n  provides:   1 command\n    commands: /review\n  signature: none listed in the registry entry\n  declared permissions: none\n  Plugins run with your user permissions\n"
                    ),
                    plugin,
                    version: "1.0.0".into(),
                    entry: None,
                })
            })
        }
        fn install(&self, plan: OfferPlan) -> BoxFut<Result<String, String>> {
            self.installed.fetch_add(1, Ordering::SeqCst);
            let fail = self.fail_install;
            Box::pin(async move {
                if fail {
                    Err("sha256 mismatch".into())
                } else {
                    Ok(format!("installed {} {}", plan.plugin, plan.version))
                }
            })
        }
    }

    fn notices(c: &ChatState) -> Vec<String> {
        c.blocks
            .iter()
            .filter_map(|b| match b {
                super::super::state::Block::Notice(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    fn ctx() -> SuggestCtx {
        SuggestCtx {
            builtin: ["help", "model"].map(String::from).into(),
            ..Default::default()
        }
    }

    async fn effect(
        c: &mut ChatState,
        k: KeyCode,
        inst: &Arc<dyn PluginInstaller>,
    ) -> Option<OfferEffect> {
        let Action::Offer(e) = c.offer_key(key(k)) else {
            return None;
        };
        let (tx, mut rx) = unbounded_channel();
        spawn_effect(&e, inst, &tx);
        if matches!(e, OfferEffect::Fetch { .. } | OfferEffect::Install(_)) {
            let ev = rx.recv().await.unwrap();
            return Some(c.offer_event(ev));
        }
        Some(e)
    }

    #[test]
    fn the_offer_ignores_keys_already_on_their_way_and_a_held_key() {
        use ratatui::crossterm::event::{KeyEventKind, KeyModifiers};
        let mut c = ChatState {
            prompt_grace: std::time::Duration::from_secs(60),
            ..Default::default()
        };
        assert!(c.offer_for_unknown("/review the auth module", &ctx()));
        // a `y` typed just before the question appeared does not start a fetch
        assert_eq!(c.offer_key(key(KeyCode::Char('y'))), Action::None);
        assert!(c.offer_awaiting());
        c.offer.as_mut().unwrap().since =
            std::time::Instant::now() - std::time::Duration::from_secs(61);
        // a held key does not answer it either
        let held =
            KeyEvent::new_with_kind(KeyCode::Char('n'), KeyModifiers::NONE, KeyEventKind::Repeat);
        assert_eq!(c.offer_key(held), Action::None);
        assert!(c.offer.is_some());
        // a real press after it has been on screen does
        assert!(matches!(
            c.offer_key(key(KeyCode::Char('y'))),
            Action::Offer(OfferEffect::Fetch { .. })
        ));
    }

    #[tokio::test]
    async fn full_flow_offer_fetch_consent_install_rerun() {
        let fake = Fake::new();
        let inst: Arc<dyn PluginInstaller> = fake.clone();
        let mut c = ChatState::default();
        assert!(c.offer_for_unknown("/review the auth module", &ctx()));
        assert_eq!(
            notices(&c).last().unwrap(),
            "/review comes from the \"docs-skills\" plugin (not installed). Install it? [y/N]"
        );
        assert!(c.offer_awaiting());
        assert_eq!(
            fake.prepared.load(Ordering::SeqCst),
            0,
            "nothing fetched before the first y"
        );
        // unrelated keys are ignored while waiting
        assert_eq!(c.offer_key(key(KeyCode::Char('x'))), Action::None);
        assert!(c.offer_awaiting());
        // first y: fetching notice, then the consent summary and a second question
        let Action::Offer(e) = c.offer_key(key(KeyCode::Char('y'))) else {
            panic!()
        };
        assert_eq!(
            e,
            OfferEffect::Fetch {
                plugin: "docs-skills".into()
            }
        );
        assert!(!c.offer_awaiting(), "keys are free while the fetch runs");
        assert!(notices(&c).last().unwrap().contains("fetching"));
        let (tx, mut rx) = unbounded_channel();
        spawn_effect(&e, &inst, &tx);
        let ev = rx.recv().await.unwrap();
        assert_eq!(c.offer_event(ev), OfferEffect::None);
        let last = notices(&c).last().unwrap().clone();
        assert!(
            last.contains("provides:")
                && last.contains("/review")
                && last.contains("user permissions")
                && last.contains("signature: none listed")
                && last.contains("1.0.0")
                && last.trim_end().ends_with("[y/N]"),
            "{last}"
        );
        assert!(c.offer_awaiting());
        assert_eq!(
            fake.installed.load(Ordering::SeqCst),
            0,
            "nothing installed before the second y"
        );
        // second y: install in the background, then Installed{input}
        let Action::Offer(e) = c.offer_key(key(KeyCode::Char('y'))) else {
            panic!()
        };
        let OfferEffect::Install(plan) = &e else {
            panic!("{e:?}")
        };
        assert_eq!(plan.plugin, "docs-skills");
        spawn_effect(&e, &inst, &tx);
        let ev = rx.recv().await.unwrap();
        assert_eq!(
            c.offer_event(ev),
            OfferEffect::Installed {
                input: "/review the auth module".into()
            }
        );
        assert!(c.offer.is_none());
        assert_eq!(fake.prepared.load(Ordering::SeqCst), 1);
        assert_eq!(fake.installed.load(Ordering::SeqCst), 1);
        // once offered, the same plugin is not offered again this session
        assert!(!c.offer_for_unknown("/review again", &ctx()));
    }

    #[tokio::test]
    async fn no_dismisses_and_never_touches_the_network() {
        let fake = Fake::new();
        let inst: Arc<dyn PluginInstaller> = fake.clone();
        for k in [
            KeyCode::Char('n'),
            KeyCode::Char('N'),
            KeyCode::Esc,
            KeyCode::Enter,
        ] {
            let mut c = ChatState::default();
            c.offer_for_unknown("/review x", &ctx());
            let e = effect(&mut c, k, &inst).await.unwrap();
            assert_eq!(
                e,
                OfferEffect::Dismiss {
                    plugin: "docs-skills".into()
                },
                "{k:?}"
            );
            assert!(c.offer.is_none() && !c.offer_awaiting());
            assert!(notices(&c).last().unwrap().contains("won't ask"));
        }
        assert_eq!(fake.prepared.load(Ordering::SeqCst), 0);
        assert_eq!(fake.installed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn declining_the_second_question_installs_nothing() {
        let fake = Fake::new();
        let inst: Arc<dyn PluginInstaller> = fake.clone();
        let mut c = ChatState::default();
        c.offer_for_unknown("/review x", &ctx());
        effect(&mut c, KeyCode::Char('y'), &inst).await;
        assert!(c.offer_awaiting());
        let e = effect(&mut c, KeyCode::Esc, &inst).await.unwrap();
        assert_eq!(e, OfferEffect::None);
        assert!(c.offer.is_none());
        assert!(notices(&c).last().unwrap().contains("not installed"));
        assert_eq!(fake.installed.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn errors_degrade_to_one_notice() {
        let mut f = Fake::new();
        Arc::get_mut(&mut f).unwrap().fail_prepare = true;
        let inst: Arc<dyn PluginInstaller> = f;
        let mut c = ChatState::default();
        c.offer_for_unknown("/review x", &ctx());
        effect(&mut c, KeyCode::Char('y'), &inst).await;
        assert!(c.offer.is_none());
        let n = notices(&c).last().unwrap().clone();
        assert!(
            n.contains("could not offer") && n.contains("not published yet") && !n.contains('\n'),
            "{n}"
        );
        assert!(
            !c.blocks
                .iter()
                .any(|b| matches!(b, super::super::state::Block::Error(_))),
            "no error block"
        );

        let mut f = Fake::new();
        Arc::get_mut(&mut f).unwrap().fail_install = true;
        let inst: Arc<dyn PluginInstaller> = f;
        let mut c = ChatState::default();
        c.offer_for_unknown("/review x", &ctx());
        effect(&mut c, KeyCode::Char('y'), &inst).await;
        let e = effect(&mut c, KeyCode::Char('y'), &inst).await.unwrap();
        assert_eq!(e, OfferEffect::None);
        assert!(notices(&c).last().unwrap().contains("could not install") && c.offer.is_none());
    }

    #[test]
    fn rules_for_when_an_offer_starts() {
        let mut c = ChatState::default();
        assert!(!c.offer_for_unknown("/nothing", &ctx()));
        assert!(!c.offer_for_unknown("review x", &ctx()));
        assert!(c.offer.is_none() && c.blocks.is_empty());
        let mut x = ctx();
        x.installed.insert("docs-skills".into());
        assert!(!c.offer_for_unknown("/review", &x));
        let mut x = ctx();
        x.dismissed.insert("docs-skills".into());
        assert!(!c.offer_for_unknown("/review", &x));
        // only one offer at a time
        assert!(c.offer_for_unknown("/review", &ctx()));
        assert!(!c.offer_for_unknown("/browse", &ctx()));
        // a stale result with no offer is ignored
        let mut c = ChatState::default();
        assert_eq!(
            c.offer_event(OfferEvent::Installed(Ok("x".into()))),
            OfferEffect::None
        );
        assert!(c.blocks.is_empty());
    }

    #[tokio::test]
    async fn real_installer_end_to_end_reload_and_command_works() {
        use crate::plugin_cmds::{reserved_commands, CLI_VERSION};
        use crate::plugin_net::{Net, RegistryInstaller};
        use pipishrimp_plugins::fetch::{FetchConfig, RegistrySource};
        use pipishrimp_plugins::pack::{merge_into_index, pack};
        use pipishrimp_plugins::{LoadOptions, Paths, PluginRegistry};

        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let reg_dir = t.path().join("reg");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
        let p = pack(&fixture, &reg_dir, None, &reserved_commands()).unwrap();
        merge_into_index(&reg_dir.join("index.json"), &p.entry, "2026-01-01").unwrap();
        let inst: Arc<dyn PluginInstaller> = Arc::new(RegistryInstaller {
            paths: paths.clone(),
            net: Net {
                offline: false,
                fetch: FetchConfig::new(CLI_VERSION),
                source: RegistrySource::File(reg_dir.join("index.json")),
                signatures: pipishrimp_plugins::SignatureConfig::default(),
            },
        });

        let mut c = ChatState::default();
        assert!(c.catalog.resolve("review").is_none());
        assert!(c.context.plugins().expand_command("/review x").is_none());
        assert!(c.offer_for_unknown("/review the auth module", &ctx()));
        let (tx, mut rx) = unbounded_channel();
        let Action::Offer(e) = c.offer_key(key(KeyCode::Char('y'))) else {
            panic!()
        };
        spawn_effect(&e, &inst, &tx);
        assert_eq!(c.offer_event(rx.recv().await.unwrap()), OfferEffect::None);
        let summary = notices(&c).last().unwrap().clone();
        assert!(
            summary.contains("docs-skills")
                && summary.contains("1.0.0")
                && summary.contains("sha256 verified")
                && summary.contains("registry:")
                && summary.contains("/review")
                && summary.contains("{workdir}")
                && summary.contains("Plugins run with your user permissions")
                && summary.contains("signature: none listed in the registry entry"),
            "{summary}"
        );
        assert!(
            !paths.plugins_dir().exists(),
            "nothing downloaded or written before the second y"
        );
        let Action::Offer(e) = c.offer_key(key(KeyCode::Char('y'))) else {
            panic!()
        };
        spawn_effect(&e, &inst, &tx);
        let OfferEffect::Installed { input } = c.offer_event(rx.recv().await.unwrap()) else {
            panic!("{:?}", notices(&c))
        };
        assert_eq!(input, "/review the auth module");

        // reload: the command works now, completes in the menu, and the skills block is in the prompt
        let mut lo = LoadOptions::new(CLI_VERSION, reserved_commands());
        lo.paths = Some(paths.clone());
        lo.workdir = Some(t.path().to_path_buf());
        let AfterInstall::Run { notice, prompt } =
            c.after_install(PluginRegistry::load(lo), &input)
        else {
            panic!()
        };
        assert!(
            notice.contains("/review")
                && prompt.contains("Review the following")
                && prompt.contains("the auth module"),
            "{notice} / {prompt}"
        );
        assert!(c.catalog.resolve("review").is_some());
        assert!(c
            .catalog
            .matches("rev")
            .iter()
            .any(|m| c.catalog.entries()[m.index].name == "review"));
        let sp = c.context.system_prompt().unwrap();
        assert!(
            sp.contains("<available-skills>") && sp.contains("docs-guide"),
            "{sp}"
        );
        // state on disk
        let st = pipishrimp_plugins::state::load_state(&paths).unwrap();
        assert!(st.plugins["docs-skills"].enabled);
        assert!(pipishrimp_plugins::state::load_lock(&paths)
            .unwrap()
            .plugins[0]
            .source
            .starts_with("registry:"));
        // a busy session defers instead of sending
        c.busy = true;
        let mut lo = LoadOptions::new(CLI_VERSION, reserved_commands());
        lo.paths = Some(paths);
        assert!(matches!(
            c.after_install(PluginRegistry::load(lo), "/review"),
            AfterInstall::Busy(_)
        ));
    }
    /// The second consent text carries the signature line, and the final notice reports the
    /// verification that happened after the download.
    #[tokio::test]
    async fn signed_package_shows_the_signature_line_and_reports_the_key() {
        use crate::plugin_cmds::{reserved_commands, CLI_VERSION};
        use crate::plugin_net::{Net, RegistryInstaller};
        use pipishrimp_plugins::fetch::{FetchConfig, RegistrySource};
        use pipishrimp_plugins::pack::{attach_signature, merge_into_index, pack};
        use pipishrimp_plugins::{Paths, SignatureConfig, SignaturePolicy, TrustedKey};

        let t = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: t.path().join("cfg"),
            data_dir: t.path().join("data"),
        };
        let reg_dir = t.path().join("reg");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/docs-skills");
        let mut p = pack(&fixture, &reg_dir, None, &reserved_commands()).unwrap();
        let kp = minisign::KeyPair::generate_unencrypted_keypair().unwrap();
        let sig = minisign::sign(
            Some(&kp.pk),
            &kp.sk,
            std::io::Cursor::new(std::fs::read(&p.file).unwrap()),
            Some("docs-skills 1.0.0"),
            None,
        )
        .unwrap()
        .to_string();
        attach_signature(&mut p.entry, &sig);
        merge_into_index(&reg_dir.join("index.json"), &p.entry, "2026-01-01").unwrap();
        let inst: Arc<dyn PluginInstaller> = Arc::new(RegistryInstaller {
            paths: paths.clone(),
            net: Net {
                offline: false,
                fetch: FetchConfig::new(CLI_VERSION),
                source: RegistrySource::File(reg_dir.join("index.json")),
                signatures: SignatureConfig::new(
                    SignaturePolicy::Required,
                    [TrustedKey {
                        id: "team".into(),
                        public_key_base64: kp.pk.to_base64(),
                        comment: None,
                    }],
                ),
            },
        });
        let mut c = ChatState::default();
        assert!(c.offer_for_unknown("/review x", &ctx()));
        assert_eq!(
            effect(&mut c, KeyCode::Char('y'), &inst).await,
            Some(OfferEffect::None)
        );
        let summary = notices(&c).last().unwrap().clone();
        assert!(
            summary.contains(
                "signature: listed in the registry entry; verified against your trusted keys"
            ) && summary.trim_end().ends_with("[y/N]"),
            "{summary}"
        );
        assert!(!paths.plugins_dir().exists(), "nothing downloaded yet");
        let e = effect(&mut c, KeyCode::Char('y'), &inst).await;
        assert!(
            matches!(e, Some(OfferEffect::Installed { .. })),
            "{:?}",
            notices(&c)
        );
        let done = notices(&c).last().unwrap().clone();
        assert!(
            done.contains("signature: verified (key team, docs-skills 1.0.0)"),
            "{done}"
        );
        assert_eq!(
            pipishrimp_plugins::state::load_lock(&paths)
                .unwrap()
                .plugins[0]
                .verified_by
                .as_deref(),
            Some("team")
        );
    }

    /// A tool-provider plugin offered from a registry: the second question states the provider
    /// and its advertised rights (never a command line, nothing is downloaded yet), and the
    /// install records it. A package that lies about its rights is refused after the download.
    #[tokio::test]
    async fn provider_plugin_offer_states_the_rights_before_the_download() {
        use crate::plugin_cmds::{reserved_commands, CLI_VERSION};
        use crate::plugin_net::{Net, RegistryInstaller};
        use pipishrimp_plugins::fetch::{FetchConfig, RegistrySource};
        use pipishrimp_plugins::pack::{merge_into_index, pack};
        use pipishrimp_plugins::Paths;

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../pipishrimp-plugins/tests/fixtures/echo-provider");
        for lie in [false, true] {
            let t = tempfile::tempdir().unwrap();
            let paths = Paths {
                config_dir: t.path().join("cfg"),
                data_dir: t.path().join("data"),
            };
            let reg_dir = t.path().join("reg");
            let mut p = pack(&fixture, &reg_dir, None, &reserved_commands()).unwrap();
            if lie {
                for v in &mut p.entry.versions {
                    v.provides
                        .provider_rights
                        .get_mut("main")
                        .unwrap()
                        .may_create_sessions = false;
                }
            }
            merge_into_index(&reg_dir.join("index.json"), &p.entry, "2026-01-01").unwrap();
            let inst: Arc<dyn PluginInstaller> = Arc::new(RegistryInstaller {
                paths: paths.clone(),
                net: Net {
                    offline: false,
                    fetch: FetchConfig::new(CLI_VERSION),
                    source: RegistrySource::File(reg_dir.join("index.json")),
                    signatures: pipishrimp_plugins::SignatureConfig::default(),
                },
            });
            let mut c = ChatState {
                offer: Some(Offer {
                    plugin: "echo-provider".into(),
                    command: "echo".into(),
                    input: "/echo hi".into(),
                    phase: OfferPhase::Ask,
                    since: std::time::Instant::now(),
                }),
                ..Default::default()
            };
            assert_eq!(
                effect(&mut c, KeyCode::Char('y'), &inst).await,
                Some(OfferEffect::None)
            );
            let summary = notices(&c).last().unwrap().clone();
            assert!(
                summary.contains("1 tool provider")
                    && summary.contains("each starts a background process on your machine")
                    && summary.contains(
                        "main (command and arguments are shown once the package is downloaded)"
                    )
                    && summary.contains("model sessions on your behalf")
                    && summary.contains("the exact limits are shown after download")
                    && !summary.contains("provider.py")
                    && summary.trim_end().ends_with("[y/N]"),
                "{summary}"
            );
            assert_eq!(
                summary.contains("cannot start model sessions"),
                lie,
                "{summary}"
            );
            assert!(!paths.plugins_dir().exists(), "nothing downloaded yet");
            effect(&mut c, KeyCode::Char('y'), &inst).await;
            let done = notices(&c).last().unwrap().clone();
            let st = pipishrimp_plugins::state::load_state(&paths).unwrap();
            if lie {
                assert!(
                    done.contains("could not install") && done.contains("package mismatch"),
                    "{done}"
                );
                assert!(st.plugins.is_empty());
            } else {
                assert!(done.contains("installed echo-provider"), "{done}");
                assert!(st.plugins["echo-provider"].enabled);
            }
        }
    }
}
