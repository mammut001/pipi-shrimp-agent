//! TUI event loop (the only impure part): terminal, core connection, tasks.

use std::sync::Arc;
use std::time::Duration;

use pipishrimp_protocol::{ClientKind, SessionCreateParams};
use ratatui::crossterm::event::{EnableBracketedPaste, Event as TermEvent, KeyEventKind};
use ratatui::crossterm::execute;
use tokio::sync::mpsc;

use super::input::{self, History};
use super::offer::{spawn_effect, AfterInstall, OfferEffect, OfferEvent};
use super::render;
use super::state::{Action, ChatState, Command};
use super::term;
use crate::client::ClientError;
use crate::client::{turn_params, with_orchestrator, Client, EventRx};
use crate::launcher::CoreLauncher;
use crate::onboarding::resolve::{resolve, Overrides, ResolveError};
use crate::onboarding::secrets::SecretStore;
use crate::onboarding::state::{Action as OAction, OnboardState};
use crate::onboarding::{self, config, validate};
use crate::plugin_net::{BoxFut, OfferPlan, PluginInstaller, RegistryInstaller};
use crate::session;

enum Mode {
    Chat,
    Onboard(Box<OnboardState>),
}

/// What `handle_action` needs for plugin offers.
struct Services {
    installer: Arc<dyn PluginInstaller>,
    offer_tx: mpsc::UnboundedSender<OfferEvent>,
    int_tx: mpsc::UnboundedSender<Internal>,
    /// pid of the running `research run` child, if any.
    research: Arc<std::sync::Mutex<Option<u32>>>,
}

/// Installer used when there is no config/data directory (offers then explain why).
struct NoInstaller;

impl PluginInstaller for NoInstaller {
    fn prepare(&self, _plugin: &str) -> BoxFut<Result<OfferPlan, String>> {
        Box::pin(async {
            Err("no config/data directory available (set PIPISHRIMP_CONFIG_DIR and PIPI_SHRIMP_DATA_DIR)".to_string())
        })
    }
    fn install(&self, _plan: OfferPlan) -> BoxFut<Result<String, String>> {
        Box::pin(async { Err("nothing to install".to_string()) })
    }
}

/// Set by `pipishrimp -c` (via `request_continue`); consumed by the first connect.
static CONTINUE_LATEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn request_continue() {
    CONTINUE_LATEST.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// A line to show when the chat opens (set by `main`, e.g. "a newer version is out").
static STARTUP_NOTICE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub fn set_startup_notice(text: String) {
    *STARTUP_NOTICE.lock().unwrap() = Some(text);
}

enum Internal {
    Validation(Result<(), String>),
    Models(Result<Vec<String>, String>),
    Sessions(Vec<(String, String)>),
    /// A line from the background research loop.
    Note(String),
    /// A `!command` finished: (command, output, exit code).
    ShellDone(String, String, Option<i32>),
    /// `/compact` answered: (session id, result).
    Compacted(
        String,
        Result<pipishrimp_protocol::SessionCompactResult, String>,
    ),
}

pub async fn run_tui(
    launcher: &dyn CoreLauncher,
    store: Arc<dyn SecretStore>,
) -> anyhow::Result<()> {
    run_tui_with_commands(launcher, store, vec![]).await
}

/// Like [`run_tui`], with extra slash commands (e.g. from plugins) added to the
/// autocomplete catalog. They never shadow built-ins. Accepted plugin offers install from the
/// registry configured for this process.
pub async fn run_tui_with_commands(
    launcher: &dyn CoreLauncher,
    store: Arc<dyn SecretStore>,
    extra: Vec<super::commands::CommandEntry>,
) -> anyhow::Result<()> {
    let installer: Arc<dyn PluginInstaller> = match RegistryInstaller::from_process() {
        Some(i) => Arc::new(i),
        None => Arc::new(NoInstaller),
    };
    run(launcher, store, false, extra, installer).await
}

/// Like [`run_tui_with_commands`] with an explicit installer (tests, demos).
pub async fn run_tui_with_installer(
    launcher: &dyn CoreLauncher,
    store: Arc<dyn SecretStore>,
    extra: Vec<super::commands::CommandEntry>,
    installer: Arc<dyn PluginInstaller>,
) -> anyhow::Result<()> {
    run(launcher, store, false, extra, installer).await
}

/// `pipishrimp login` / `config`: onboarding only, then exit.
pub async fn run_login(store: Arc<dyn SecretStore>) -> anyhow::Result<()> {
    struct NoCore;
    impl CoreLauncher for NoCore {
        fn launch(&self) -> anyhow::Result<Box<dyn crate::client::Transport>> {
            anyhow::bail!("login does not start a core")
        }
    }
    run(&NoCore, store, true, vec![], Arc::new(NoInstaller)).await
}

async fn next_event(rx: &mut Option<EventRx>) -> Option<pipishrimp_protocol::EventEnvelope> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

fn try_resolve(
    store: &dyn SecretStore,
) -> Result<crate::onboarding::resolve::Resolved, ResolveError> {
    // A file that cannot be read is not "nothing configured": say why.
    let cfg = config::load().map_err(|e| {
        let path = config::config_path().unwrap_or_default();
        ResolveError::Invalid(format!("cannot read {}: {e}", path.display()))
    })?;
    resolve(
        &Overrides::default(),
        cfg.as_ref(),
        &|k| std::env::var(k).ok(),
        store,
    )
}

/// What to show about the loaded context: the context files, and plugins or command files that
/// were skipped (they would otherwise just be missing).
fn context_notices(context: &session::ContextLoader) -> Vec<String> {
    let mut lines = context.notices();
    let warnings = context.plugins().warnings();
    lines.extend(warnings.iter().map(|w| format!("plugin: {w}")));
    lines
}

/// Settings `run` reads once at startup, read again after the config file was repaired.
fn reload_saved_settings(chat: &mut ChatState) {
    reload_orchestrator(chat);
    chat.effort = config::saved_effort(config::load().ok().flatten().as_ref());
    let mouse = config::load_mouse();
    if mouse != chat.mouse {
        chat.mouse = mouse;
        term::set_mouse_capture(mouse);
    }
}

fn reload_orchestrator(chat: &mut ChatState) {
    chat.agents.cfg = config::load_orchestrator();
    chat.agents.clamp_selection();
}

/// Onboarding saved a provider: connect with it.
async fn finish_onboarding(
    launcher: &dyn CoreLauncher,
    chat: &mut ChatState,
    client: &mut Option<Client>,
    events: &mut Option<EventRx>,
    store: &dyn SecretStore,
) {
    match try_resolve(store) {
        Ok(r) => {
            // Saving may have changed it (another provider drops the suggested worker model).
            reload_orchestrator(chat);
            connect(launcher, chat, client, events, Some(&r)).await;
        }
        Err(e) => chat.notice(format!("{e}")),
    }
}

async fn run(
    launcher: &dyn CoreLauncher,
    store: Arc<dyn SecretStore>,
    login_only: bool,
    extra_commands: Vec<super::commands::CommandEntry>,
    installer: Arc<dyn PluginInstaller>,
) -> anyhow::Result<()> {
    let mut chat = ChatState {
        prompt_grace: super::state::PROMPT_GRACE,
        typing_hold: super::state::TYPING_HOLD,
        answer_hold: super::state::ANSWER_HOLD,
        ..Default::default()
    };
    chat.catalog.extend(extra_commands);
    chat.agents.cfg = config::load_orchestrator();
    chat.mouse = !login_only && config::load_mouse();
    if !login_only {
        chat.context = session::ContextLoader::from_process();
        // Repo-supplied context is untrusted: show what was loaded.
        chat.startup_notices = context_notices(&chat.context);
        chat.cwd = std::env::current_dir().ok();
        chat.startup_notices
            .extend(STARTUP_NOTICE.lock().unwrap().take());
        // Started in the home folder: say how to pick a project. Kept with the other startup
        // notices so onboarding or /retry, whose first connect clears the transcript, keeps it.
        if startup_home_hint(chat.cwd.as_deref(), super::cwd::home_dir().as_deref()) {
            chat.startup_notices.push(super::cwd::HOME_HINT.to_string());
        }
        // Shown now (onboarding, config problems) and again by the first `connect`.
        for line in chat.startup_notices.clone() {
            chat.notice(line);
        }
    }
    let hist_path = input::history_path();
    if let Some(p) = &hist_path {
        chat.history = History::from_entries(input::load_history(p));
    }
    let mut client: Option<Client> = None;
    let mut events: Option<EventRx> = None;
    let mut mode = Mode::Chat;

    // The saved thinking effort (`/effort`), sent with every turn; PIPISHRIMP_EFFORT wins.
    chat.effort = config::saved_effort(config::load().ok().flatten().as_ref());
    let first = try_resolve(store.as_ref());
    match &first {
        _ if login_only => mode = Mode::Onboard(Box::new(OnboardState::from_process_env())),
        Err(ResolveError::NotConfigured(_)) => mode = Mode::Onboard(Box::new(OnboardState::from_process_env())),
        Err(e) => chat.notice(format!("provider config problem: {e}\n  fix it, then type /retry (or /provider to reconfigure)")),
        Ok(_) => {}
    }
    if let (Mode::Chat, Ok(r)) = (&mode, &first) {
        connect(launcher, &mut chat, &mut client, &mut events, Some(r)).await;
    }

    let (key_tx, mut key_rx) = mpsc::unbounded_channel::<TermEvent>();
    std::thread::spawn(move || loop {
        use ratatui::crossterm::event;
        if key_tx.is_closed() {
            break;
        }
        if event::poll(Duration::from_millis(100)).unwrap_or(false) {
            match event::read() {
                Ok(e) => {
                    if key_tx.send(e).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    let (int_tx, mut int_rx) = mpsc::unbounded_channel::<Internal>();
    let (offer_tx, mut offer_rx) = mpsc::unbounded_channel::<OfferEvent>();
    let svc = Services {
        installer,
        offer_tx,
        int_tx: int_tx.clone(),
        research: Arc::new(std::sync::Mutex::new(None)),
    };

    let mut terminal = ratatui::init();
    term::chain_panic_hook();
    // Closing the terminal window (SIGHUP) or `kill` (SIGTERM) must not leave a running command
    // behind: tools run in their own process groups, out of the signal's reach. Ctrl-C is a key
    // press in raw mode and is handled by the event loop.
    #[cfg(unix)]
    {
        let research = svc.research.clone();
        tokio::spawn(async move {
            use tokio::signal::unix::{signal, SignalKind};
            let (Ok(mut term), Ok(mut hup)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::hangup()),
            ) else {
                return;
            };
            let code = tokio::select! { _ = term.recv() => 143, _ = hup.recv() => 129 };
            term::restore_terminal();
            // `agent:<name>` workers have their own process groups. First: the tool kill below
            // can block.
            pipishrimp_core::external::kill_live_groups();
            if let Some(pid) = *research.lock().unwrap() {
                // `research run` takes its own agent down on SIGTERM
                unsafe { libc::kill(pid as i32, libc::SIGTERM) };
            }
            pipishrimp_engine::tools::process_manager::kill_all();
            pipishrimp_core::completion::acceptance::kill_running();
            pipishrimp_plugins::supervisor::shutdown_all();
            std::process::exit(code);
        });
    }
    // Stray stderr writes (from the in-process core, panics in tasks, ...) must not
    // corrupt the alternate screen; keep them in a log until we exit.
    let _stderr_guard = term::log_path().and_then(|p| term::StderrGuard::redirect(&p));
    let _ = terminal.clear();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    term::set_mouse_capture(chat.mouse);
    let mut ticker = tokio::time::interval(Duration::from_millis(200));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut last_draw: Option<std::time::Instant> = None;
    let result = async {
        loop {
            // Keys and events that are already waiting go into one frame, not one each: text sent
            // to the terminal without bracketed paste, or a fast stream, would lag behind.
            let more = !key_rx.is_empty() || events.as_ref().is_some_and(|e| !e.is_empty());
            let just_drawn = last_draw.is_some_and(|t| t.elapsed() < Duration::from_millis(33));
            if dirty && !(more && just_drawn) {
                last_draw = Some(std::time::Instant::now());
                terminal.draw(|f| match &mode {
                    Mode::Chat => render::draw(f, &chat),
                    Mode::Onboard(o) => onboarding::render::draw(f, o),
                })?;
                dirty = false;
            }
            tokio::select! {
                Some(te) = key_rx.recv() => {
                    if !matches!(te, TermEvent::Key(k) if k.kind == KeyEventKind::Release) {
                        dirty = true;
                    }
                    match (&mut mode, te) {
                        (Mode::Onboard(o), TermEvent::Key(k)) if k.kind != KeyEventKind::Release => {
                            match o.on_key(k) {
                                OAction::None => {}
                                OAction::Cancel => {
                                    if login_only { break; }
                                    mode = Mode::Chat;
                                }
                                OAction::StartValidation => {
                                    if let Some(out) = o.outcome() {
                                        let tx = int_tx.clone();
                                        tokio::spawn(async move {
                                            let r = validate::validate_key(
                                                out.provider.style, &out.config.base_url.clone()
                                                    .unwrap_or_else(|| out.provider.base_url.to_string()),
                                                &out.api_key).await;
                                            let _ = tx.send(Internal::Validation(r));
                                        });
                                    }
                                }
                                OAction::Save => {
                                    if let Some(out) = o.outcome() {
                                        let r = onboarding::persist(&out, store.as_ref())
                                            .map_err(|e| e.to_string());
                                        let mut note = format!(
                                            "{} / {}", out.provider.name,
                                            out.config.model.clone().unwrap_or_default());
                                        if let Some(p) = store.file_location(&onboarding::secrets::account_for(out.provider.id)) {
                                            note.push_str(&format!("\nAPI key saved in {} (no OS keychain available)", p.display()));
                                        }
                                        if let Some(line) = o.env_key_note().or_else(|| o.env_override_note()) {
                                            note.push('\n');
                                            note.push_str(&line);
                                        }
                                        o.saved_note = Some(note);
                                        o.set_saved(r);
                                    }
                                }
                                OAction::Finished => {
                                    if login_only { break; }
                                    mode = Mode::Chat;
                                    finish_onboarding(launcher, &mut chat, &mut client, &mut events, store.as_ref()).await;
                                }
                            }
                        }
                        (Mode::Onboard(o), TermEvent::Paste(t)) => o.on_paste(&t),
                        (Mode::Chat, TermEvent::Paste(t)) => {
                            chat.on_paste(&t);
                            request_arg_data(&mut chat, client.as_ref(), &int_tx);
                        }
                        (Mode::Chat, TermEvent::Mouse(m)) => chat.on_mouse(m),
                        (Mode::Chat, TermEvent::Key(k)) if k.kind != KeyEventKind::Release => {
                            let queued_before = chat.queued.len();
                            let action = chat.on_key(k);
                            request_arg_data(&mut chat, client.as_ref(), &int_tx);
                            if let (Action::Submit(text), Some(p)) = (&action, &hist_path) {
                                input::append_history(p, text);
                            } else if let (Action::Shell(cmd), Some(p)) = (&action, &hist_path) {
                                input::append_history(p, &format!("!{cmd}"));
                            } else if let (Action::Steer(text), Some(p)) = (&action, &hist_path) {
                                input::append_history(p, text);
                            } else if chat.queued.len() > queued_before {
                                if let (Some(p), Some(t)) = (&hist_path, chat.queued.last()) {
                                    input::append_history(p, t);
                                }
                            }
                            if action == Action::Redraw {
                                let _ = terminal.clear();
                            }
                            if handle_action(action, &mut chat, &mut client, &mut events, &mut mode, launcher, store.as_ref(), &svc).await {
                                break;
                            }
                            // A handler may have opened a picker (prefilled input): load its list.
                            chat.sync_menu();
                            request_arg_data(&mut chat, client.as_ref(), &int_tx);
                        }
                        _ => {}
                    }
                }
                // A lone y / a / n answers the prompt once nothing followed it for a moment. Keys
                // already waiting go first: they may make it the start of a message.
                _ = tokio::time::sleep_until(
                    chat.held_deadline().unwrap_or_else(std::time::Instant::now).into()
                ), if matches!(mode, Mode::Chat) && chat.held_deadline().is_some() => {
                    if key_rx.is_empty() {
                        dirty = true;
                        let action = chat.fire_held(std::time::Instant::now());
                        if handle_action(action, &mut chat, &mut client, &mut events, &mut mode, launcher, store.as_ref(), &svc).await {
                            break;
                        }
                    } else {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }
                _ = ticker.tick() => {
                    chat.tick = chat.tick.wrapping_add(1);
                    // Pick up the live model list fetched in the background (no keypress needed).
                    match &mut mode {
                        Mode::Onboard(o) => {
                            o.poll_models();
                            dirty = true;
                        }
                        Mode::Chat => {
                            if chat.needs_tick_redraw() {
                                dirty = true;
                            }
                        }
                    }
                }
                Some(i) = int_rx.recv() => {
                    dirty = true;
                    match i {
                        Internal::Models(r) => chat.set_models(r),
                        Internal::Sessions(l) => chat.set_sessions(l),
                        Internal::Note(line) => chat.notice(line),
                        Internal::ShellDone(cmd, out, code) => {
                            chat.shell_running = None;
                            chat.shell_done(&cmd, &out, code);
                        }
                        Internal::Compacted(sid, r) => {
                            compaction_done(&mut chat, &client, &sid, r).await;
                        }
                        Internal::Validation(r) => {
                            if let Mode::Onboard(o) = &mut mode {
                                o.set_validation(r);
                            }
                        }
                    }
                }
                Some(ev) = offer_rx.recv() => {
                    dirty = true;
                    let effect = chat.offer_event(ev);
                    handle_offer_effect(effect, &mut chat, &client, &svc).await;
                }
                ev = next_event(&mut events) => {
                    dirty = true;
                    match ev {
                        Some(env) => {
                            chat.apply_event(env);
                            if std::mem::take(&mut chat.bell) && bell_enabled() {
                                use std::io::Write;
                                let mut out = std::io::stdout();
                                let _ = out.write_all(b"\x07");
                                let _ = out.flush();
                            }
                            send_after_turn(&mut chat, &client).await;
                        }
                        None => {
                            events = None;
                            client = None;
                            chat.orch_panel = None;
                            chat.busy = false;
                            chat.compacting = false;
                            chat.notice("core connection closed");
                        }
                    }
                }
                else => break,
            }
        }
        anyhow::Ok(())
    }
    .await;
    term::restore_terminal();
    stop_running_shell(&mut chat);
    // An untouched session this chat created is not worth keeping.
    if let Some(id) = chat.empty_new_session.take() {
        chat.discard.push(id);
    }
    if let Some(c) = client.as_ref() {
        flush_discards(c, &mut chat).await;
    }
    // A research run started with /research run must not outlive the chat: SIGINT makes it
    // kill its agent and eval process groups and clean up its worktree, then exit.
    #[cfg(unix)]
    let running_research = *svc.research.lock().unwrap();
    #[cfg(unix)]
    if let Some(pid) = running_research {
        unsafe { libc::kill(pid as i32, libc::SIGINT) };
        for _ in 0..30 {
            if unsafe { libc::kill(pid as i32, 0) } != 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    drop(_stderr_guard);
    result
}

async fn connect(
    launcher: &dyn CoreLauncher,
    chat: &mut ChatState,
    client: &mut Option<Client>,
    events: &mut Option<EventRx>,
    resolved: Option<&crate::onboarding::resolve::Resolved>,
) {
    let res: anyhow::Result<()> = async {
        if client.is_none() {
            let (c, e) = Client::connect(launcher.launch()?);
            *client = Some(c);
            *events = Some(e);
        }
        let c = client.as_ref().unwrap();
        let sid = session::start(
            c,
            ClientKind::Tui,
            vec!["permission.prompt".into()],
            resolved,
        )
        .await?;
        chat.model = resolved.map(|r| r.model.clone());
        chat.price = chat.model.as_deref().and_then(price_of);
        chat.cache_price = chat
            .model
            .as_deref()
            .map(cache_price_of)
            .unwrap_or_default();
        // Remembered in memory for the lazy `/model <prefix>` list (never printed or logged).
        chat.model_source = resolved.map(|r| super::menu::ModelSource {
            style: r.provider.style,
            base_url: r.base_url.clone(),
            api_key: r.api_key.clone(),
        });
        chat.models_fetch = super::menu::Fetch::Idle;
        chat.arg_data.models.clear();
        chat.orch_refresh_marks();
        chat.arg_data.model_fallback = resolved
            .map(|r| r.provider.models.iter().map(|m| m.to_string()).collect())
            .unwrap_or_default();
        if let Some(old) = chat.empty_new_session.take() {
            chat.discard.push(old);
        }
        chat.empty_new_session = Some(sid.clone());
        sweep_empty_sessions(c, Some(&sid)).await;
        chat.reset_session(sid);
        // `pipishrimp -c`: continue this folder's latest session (first connect only).
        if CONTINUE_LATEST.swap(false, std::sync::atomic::Ordering::SeqCst) {
            continue_latest(c, chat).await;
            flush_discards(c, chat).await;
        }
        // The reset above (and a resume) cleared the startup notices: show them again, once.
        for line in std::mem::take(&mut chat.startup_notices) {
            chat.notice(line);
        }
        // A saved `[orchestrator] enabled = true` applies to every new session.

        if chat.agents.enabled() {
            match c.config_set_orchestrator(&chat.agents.cfg).await {
                Ok(()) => {}
                Err(ClientError::Rpc(e))
                    if e.code == pipishrimp_protocol::error_code::METHOD_NOT_FOUND =>
                {
                    chat.notice("this core does not support orchestrator mode");
                }
                Err(e) => chat.notice(format!("could not enable orchestrator mode: {e}")),
            }
        }
        Ok(())
    }
    .await;
    if let Err(e) = res {
        *client = None;
        *events = None;
        chat.blocks.push(super::state::Block::Error(format!(
            "could not start core: {e}"
        )));
    }
}

/// Start the lazy background fetches the completion menu asked for; never blocks.
fn request_arg_data(
    chat: &mut ChatState,
    client: Option<&Client>,
    tx: &mpsc::UnboundedSender<Internal>,
) {
    if let Some(src) = chat.take_models_request() {
        let tx = tx.clone();
        tokio::spawn(async move {
            let r = onboarding::models::fetch_models(src.style, &src.base_url, &src.api_key).await;
            let _ = tx.send(Internal::Models(r));
        });
    }
    if chat.take_sessions_request() {
        match client.cloned() {
            Some(c) => {
                let tx = tx.clone();
                tokio::spawn(async move {
                    if let Ok(list) = c.session_list().await {
                        let rows = list
                            .into_iter()
                            .map(|s| (s.session_id, s.title.unwrap_or_default()))
                            .collect();
                        let _ = tx.send(Internal::Sessions(rows));
                    }
                });
            }
            None => chat.set_sessions(vec![]),
        }
    }
}

/// Signal a running `!command` to kill its process group so exiting does not wait for it.
fn stop_running_shell(chat: &mut ChatState) {
    if let Some((_, stop)) = chat.shell_running.take() {
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Send the next `/goal` continuation or queued message after a turn finishes.
async fn send_after_turn(chat: &mut ChatState, client: &Option<Client>) {
    if let Some(prompt) = chat.goal_after_turn() {
        let n = chat.goal.as_ref().map_or(0, |g| g.turns);
        let mut shown = format!(
            "\u{21bb} goal not met yet; continuing (turn {n}/{})",
            crate::goal::MAX_TURNS
        );
        let mut prompt = prompt;
        // Typed during the goal turn: goes with the next one, not after
        // the whole goal.
        let queued = chat.queued_after_turn();
        if let Some(q) = &queued {
            shown = format!("{q}\n\n{shown}");
            prompt = format!("{q}\n\n{prompt}");
        }
        if !try_send_user_turn(chat, client, &shown, &prompt).await {
            if let Some(q) = queued {
                chat.requeue_after_failed_send_shown(q, &shown);
            } else {
                chat.auto_turn = false;
            }
        }
    } else if let Some(text) = chat.queued_after_turn() {
        // Typed while the turn ran; already in the input history.
        chat.auto_turn = true;
        if !try_send_user_turn(chat, client, &text, &text).await {
            // A turn the core started itself (orchestrator results) is
            // running: wait for its end instead of dropping the message.
            chat.requeue_after_failed_send(text);
        }
    }
}

/// `/compact` finished: the chat is idle again and what was typed meanwhile is sent. After
/// Esc/Ctrl-C it goes back to the input instead, as with a cancelled turn.
async fn compaction_done(
    chat: &mut ChatState,
    client: &Option<Client>,
    sid: &str,
    result: Result<pipishrimp_protocol::SessionCompactResult, String>,
) {
    if !chat.compacting || chat.session_id.as_deref() != Some(sid) {
        return;
    }
    let cancelled = chat.cancel_requested;
    chat.compaction_ended();
    match result {
        // The `compaction` event already added the notice.
        Ok(r) if r.compacted => {}
        Ok(r) => chat.notice(format!(
            "nothing compacted: {}",
            r.reason.unwrap_or_default()
        )),
        Err(e) => chat.blocks.push(super::state::Block::Error(e)),
    }
    if cancelled {
        chat.restore_queued("compaction cancelled");
    } else {
        chat.queue_due = true;
        send_after_turn(chat, client).await;
    }
}

/// Send one user turn. `display` is what the transcript shows (what the user typed); `prompt` is
/// what the model receives (differs when a plugin slash command was expanded).
async fn send_user_turn(
    chat: &mut ChatState,
    client: &Option<Client>,
    display: &str,
    prompt: &str,
) {
    try_send_user_turn(chat, client, display, prompt).await;
}

/// The bell rings unless `PIPISHRIMP_BELL=0`.
fn bell_enabled() -> bool {
    std::env::var("PIPISHRIMP_BELL").map_or(true, |v| v != "0")
}

/// `!command`: the user's own command in the working folder, in its own process group (killed
/// whole on Ctrl-C or after 2 minutes). stdout and stderr share one pipe, so the output of every
/// part of a pipeline or list is kept, in order. At most [`SHELL_OUTPUT_MAX`] bytes are kept (the
/// end), the rest is drained.
fn run_user_shell(
    dir: &std::path::Path,
    cmd: &str,
    stop: &std::sync::atomic::AtomicBool,
) -> (String, Option<i32>) {
    use std::io::Read;
    use std::sync::atomic::Ordering;
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let (mut reader, writer) = match std::io::pipe() {
        Ok(p) => p,
        Err(e) => return (format!("could not run it: {e}"), None),
    };
    let writer2 = match writer.try_clone() {
        Ok(w) => w,
        Err(e) => return (format!("could not run it: {e}"), None),
    };
    let mut c = std::process::Command::new(shell);
    c.arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .env("NO_COLOR", "1")
        .stdin(std::process::Stdio::null())
        .stdout(writer)
        .stderr(writer2);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        c.process_group(0);
    }
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return (format!("could not run it: {e}"), None),
    };
    // The write ends live in `c`: without dropping it the reader never sees end-of-file.
    drop(c);
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = [0u8; 16 * 1024];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut bytes: Vec<u8> = Vec::new();
    let take = |chunk: Vec<u8>, bytes: &mut Vec<u8>| {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > 2 * SHELL_OUTPUT_MAX {
            bytes.drain(..bytes.len() - SHELL_OUTPUT_MAX);
        }
    };
    let kill_group = || {
        #[cfg(unix)]
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    };
    let started = std::time::Instant::now();
    let (code, why) = loop {
        match child.try_wait() {
            Ok(Some(st)) => break (st.code(), None),
            Ok(None) => {}
            Err(e) => break (None, Some(format!("could not wait for it: {e}"))),
        }
        if stop.load(Ordering::SeqCst) {
            kill_group();
            let _ = child.wait();
            break (None, Some("stopped (Ctrl-C)".to_string()));
        }
        if started.elapsed() > std::time::Duration::from_secs(120) {
            kill_group();
            let _ = child.wait();
            break (None, Some("stopped after 2 minutes".to_string()));
        }
        while let Ok(chunk) = rx.try_recv() {
            take(chunk, &mut bytes);
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
    };
    // A background job (`server &`) may hold the pipe open: take what arrives within a moment
    // and go on.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => take(chunk, &mut bytes),
            Err(_) => break,
        }
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if bytes.len() > SHELL_OUTPUT_MAX {
        let cut = text.len().saturating_sub(SHELL_OUTPUT_MAX);
        let cut = (cut..text.len())
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(text.len());
        text = format!("[earlier output cut]\n{}", &text[cut..]);
    }
    // No terminal control sequences in the transcript.
    let text: String = text
        .chars()
        .filter(|c| *c == '\n' || *c == '\t' || !c.is_control())
        .collect();
    match why {
        Some(w) => (format!("{text}\n[{w}]"), code),
        None => (text, code),
    }
}

/// Most bytes of one `!command` output kept for display.
const SHELL_OUTPUT_MAX: usize = 20_000;

/// Put `text`, which was not sent, back into an empty input.
fn restore_draft(chat: &mut ChatState, text: &str) {
    if chat.input.is_empty() {
        chat.input.set(text);
        // No completion popup over the restored draft.
        chat.menu_ui.dismissed = Some(text.to_string());
    }
}

/// [`send_user_turn`] that says whether the turn was sent.
async fn try_send_user_turn(
    chat: &mut ChatState,
    client: &Option<Client>,
    display: &str,
    prompt: &str,
) -> bool {
    let (Some(c), Some(sid)) = (client.as_ref(), chat.session_id.clone()) else {
        let m = chat.not_connected_text();
        chat.notice(m);
        return false;
    };
    if chat.context.refresh() {
        chat.notice("context files changed:");
        for line in chat.context.notices() {
            chat.notice(line);
        }
    }
    chat.begin_turn(display);
    let saved_shell = chat.shell_context.clone();
    let prompt = chat.with_shell_context(prompt);
    // `@path` attaches that file (the transcript shows what was typed).
    let cwd = chat
        .cwd
        .clone()
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    // Only what the user typed counts: not command output, goal prompts or plugin templates.
    let mentions = super::mentions::for_turn(display, &cwd);
    if !mentions.attached.is_empty() {
        chat.notice(format!("attached: {}", mentions.attached.join(", ")));
    }
    let prompt = format!("{prompt}{}", mentions.prompt_suffix);
    for (raw, why) in &mentions.images.refused {
        chat.notice(format!("@{raw}: {why}"));
    }
    let mut params = turn_params(&sid, &prompt, Some(chat.mode.permission()), vec![]);
    params.model = chat.model.clone();
    params.overrides.effort = chat.effort.clone();
    params.overrides.system_prompt = chat.context.system_prompt();
    params.overrides.system_prompt_suffix = chat.mode.prompt_suffix().map(str::to_string);
    params.images = mentions.images.loaded;
    let params = with_orchestrator(
        params,
        chat.agents.enabled().then(|| chat.agents.cfg.clone()),
    );
    let sent = c.turn_send_after_turn(params).await;
    // Esc before the turn's first event must name this turn.
    if let Ok(r) = &sent {
        chat.turn_id = Some(r.turn_id.clone());
    }
    if let Err(e) = sent {
        // The `!command` outputs go with the next attempt instead.
        chat.shell_context = saved_shell;
        chat.busy = false;
        chat.blocks.push(super::state::Block::Error(e.to_string()));
        return false;
    }
    true
}

/// Sessions nobody ever wrote to: still the default title, never touched since creation, and old
/// enough that no open chat is about to use them. Chats that were killed (closed terminal, SIGKILL)
/// cannot clean up after themselves, so the next chat does it.
pub(crate) fn stale_empty_sessions(
    list: &[crate::client::SessionSummary],
    now_ms: i64,
    current: Option<&str>,
    in_scope: impl Fn(&crate::client::SessionSummary) -> bool,
) -> Vec<String> {
    const MIN_AGE_MS: i64 = 60 * 60 * 1000;
    list.iter()
        .filter(|s| Some(s.session_id.as_str()) != current)
        .filter(|s| in_scope(s))
        .filter(|s| crate::session::never_used(s))
        .filter(|s| s.created_at.is_some_and(|c| now_ms - c > MIN_AGE_MS))
        .take(50)
        .map(|s| s.session_id.clone())
        .collect()
}

async fn sweep_empty_sessions(c: &Client, current: Option<&str>) {
    let Ok(list) = c.session_list().await else {
        return;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    // Only this folder's: another folder's chat (or the desktop app) may still be about to use theirs.
    for id in stale_empty_sessions(&list, now, current, in_this_folder) {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            c.session_delete_if_empty(&id),
        )
        .await;
    }
}

/// List price `(input, output)` USD per million tokens for a model id, from the bundled table.
fn price_of(model: &str) -> Option<(f64, f64)> {
    crate::cost::list_price(model).map(|p| (p.input_per_million, p.output_per_million))
}

/// `(cache read, cache write)` USD per million tokens, each when the table publishes it.
fn cache_price_of(model: &str) -> (Option<f64>, Option<f64>) {
    crate::cost::list_price(model)
        .map(|p| (p.cache_read_per_million, p.cache_write_per_million))
        .unwrap_or_default()
}

/// The one-time "you are in your home folder" hint: only at startup, only for exactly `~`.
fn startup_home_hint(cwd: Option<&std::path::Path>, home: Option<&std::path::Path>) -> bool {
    cwd.is_some_and(|c| super::cwd::is_home(c, home))
}

/// Relative `PIPISHRIMP_CONFIG_DIR` / `PIPI_SHRIMP_DATA_DIR` would point somewhere else after a
/// `chdir`: pin them to the folder they meant at startup.
fn absolutize_dir_env(base: &std::path::Path) {
    for k in ["PIPISHRIMP_CONFIG_DIR", "PIPI_SHRIMP_DATA_DIR"] {
        if let Some(abs) = std::env::var_os(k).and_then(|v| pinned(&v, base)) {
            std::env::set_var(k, abs);
        }
    }
}

/// `Some(base/v)` when `v` is a non-empty relative path.
fn pinned(v: &std::ffi::OsStr, base: &std::path::Path) -> Option<std::path::PathBuf> {
    let p = std::path::Path::new(v);
    (!v.is_empty() && p.is_relative()).then(|| base.join(p))
}

/// `/cd <path>` and `/cd --new <name>`: do what starting `pipishrimp` in that folder does. The
/// process moves there (tools, relative paths, research repo), the project context files are
/// read from there, and a new core session is created bound to that folder (`session.create`
/// with `projectFolder`, exactly as at startup). The model, permission mode and orchestrator
/// settings are kept (the orchestrator config lives in the core).
async fn change_folder(req: super::cwd::CdRequest, chat: &mut ChatState, client: &Option<Client>) {
    use super::cwd;
    if chat.busy || chat.agents.running_count() > 0 {
        chat.notice("cannot change folder while a turn is running (Ctrl-C to cancel it first)");
        return;
    }
    let Some(c) = client.clone() else {
        let m = chat.not_connected_text();
        chat.notice(m);
        return;
    };
    let home = cwd::home_dir();
    let base = match std::env::current_dir() {
        Ok(b) => b,
        Err(e) => {
            chat.notice(format!("cannot read the current folder: {e}"));
            return;
        }
    };
    let resolved = if req.create {
        cwd::resolve_new(&req.path, &base, home.as_deref())
    } else {
        cwd::resolve_existing(&req.path, &base, home.as_deref()).map(|p| (p, false))
    };
    let (dir, created) = match resolved {
        Ok(r) => r,
        Err(e) => {
            chat.notice(e);
            return;
        }
    };
    let shown = cwd::display_path(&dir, home.as_deref());
    if cwd::same_folder(&base, &dir) {
        chat.notice(format!("already in {shown}"));
        return;
    }
    absolutize_dir_env(&base);
    if let Err(e) = std::env::set_current_dir(&dir) {
        chat.notice(format!("cannot enter {shown}: {e}"));
        return;
    }
    let params = SessionCreateParams {
        model: chat.model.clone(),
        project_folder: Some(dir.to_string_lossy().into_owned()),
        ..Default::default()
    };
    match c.session_create(params).await {
        Ok(r) => {
            if let Some(old) = chat.empty_new_session.take() {
                chat.discard.push(old);
            }
            chat.empty_new_session = Some(r.session_id.clone());
            chat.reset_session(r.session_id);
            chat.context = session::ContextLoader::from_process();
            // The new folder's own `.pipishrimp/commands` replace the old folder's.
            let mut entries = crate::plugin_cmds::tui_command_entries(chat.context.plugins());
            entries.extend(crate::plugin_cmds::tui_installable_entries());
            chat.catalog.reset_plugin_entries(entries);
            chat.cwd = Some(dir);
            chat.notice(if created {
                format!("created {shown}: new project, new session here")
            } else {
                format!("now working in {shown}: new session here")
            });
            for line in context_notices(&chat.context) {
                chat.notice(line);
            }
            flush_discards(&c, chat).await;
        }
        Err(e) => {
            // Stay where the session is: the folder and the session must agree.
            let _ = std::env::set_current_dir(&base);
            chat.blocks.push(super::state::Block::Error(format!(
                "could not start a session in {shown}: {e}"
            )));
        }
    }
}

/// Delete the empty sessions queued in `chat.discard` (best effort, never blocks for long).
async fn flush_discards(c: &Client, chat: &mut ChatState) {
    for id in chat.discard.drain(..).collect::<Vec<_>>() {
        // Another process may have used the session since this chat made it.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            c.session_delete_if_empty(&id),
        )
        .await;
    }
}

/// Same folder as the process working directory (symlinks resolved on both sides).
use crate::session::in_this_folder;

fn age(updated_ms: i64, now_ms: i64) -> String {
    let s = ((now_ms - updated_ms) / 1000).max(0);
    match s {
        0..=89 => "just now".into(),
        90..=5399 => format!("{} min ago", s / 60),
        5400..=129_599 => format!("{} h ago", s / 3600),
        _ => format!("{} d ago", s / 86_400),
    }
}

/// Newest first; this folder's sessions unless `all`. `id  title  (age)`.
pub(crate) fn session_lines(
    list: &[crate::client::SessionSummary],
    all: bool,
    max: usize,
) -> Vec<String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut v: Vec<&crate::client::SessionSummary> =
        list.iter().filter(|s| all || in_this_folder(s)).collect();
    v.sort_by_key(|s| std::cmp::Reverse(s.updated_at.unwrap_or(0)));
    v.iter()
        .take(max)
        .map(|s| {
            let title = s
                .title
                .clone()
                .filter(|t| !t.trim().is_empty())
                .unwrap_or_else(|| "(untitled)".into());
            let when = s
                .updated_at
                .map(|u| format!("  ({})", age(u, now)))
                .unwrap_or_default();
            format!("{}  {title}{when}", s.session_id)
        })
        .collect()
}

/// What `/export` writes. A resumed chat shows only the end of the earlier conversation, so that
/// part is read back from the core; the second value says why when that was not possible.
async fn export_text(chat: &mut ChatState, client: Option<&Client>) -> (String, Option<String>) {
    let Some(resumed) = chat.resumed else {
        return (chat.transcript_markdown(), None);
    };
    let history = match (client, chat.session_id.as_deref()) {
        (Some(c), Some(sid)) => c.session_messages(sid).await.map_err(|e| e.to_string()),
        _ => Err("not connected".to_string()),
    };
    match history {
        Ok(mut messages) => {
            // Anything stored after the resume is already on screen, in more detail.
            messages.truncate(resumed.stored);
            (chat.markdown_after_resume(&messages), None)
        }
        Err(why) => {
            let mut text = chat.transcript_markdown();
            text.push_str("\n> earlier messages omitted or shortened\n");
            (text, Some(why))
        }
    }
}

/// Switch to a resumed session and show where the conversation stopped.
fn apply_resume(chat: &mut ChatState, r: crate::client::ResumeInfo) {
    if let Some(old) = chat.empty_new_session.take() {
        // The id typed may have been a prefix of the open session's.
        if old == r.session_id {
            chat.empty_new_session = Some(old);
        } else {
            chat.discard.push(old);
        }
    }
    chat.reset_session(r.session_id.clone());
    chat.notice(format!(
        "resumed {} ({} messages)",
        r.session_id, r.message_count
    ));
    for m in r.recent {
        chat.blocks.push(if m.role == "user" {
            super::state::Block::User(m.text)
        } else {
            super::state::Block::Assistant(m.text)
        });
    }
    chat.resumed = (r.message_count > 0).then_some(super::state::Resumed {
        stored: r.message_count as usize,
        preloaded: chat.blocks.len(),
    });
}

/// The core runs a session's tools in the folder the session was made in, so `/resume` of a
/// session from elsewhere moves there too: the footer, `@` files and context must agree with it.
fn follow_session_folder(chat: &mut ChatState, folder: &str) {
    use super::cwd;
    let Ok(base) = std::env::current_dir() else {
        return;
    };
    let dir = match session_folder_move(folder, &base) {
        Ok(Some(dir)) => dir,
        Ok(None) => return,
        Err(m) => return chat.notice(m),
    };
    let shown = cwd::display_path(&dir, cwd::home_dir().as_deref());
    absolutize_dir_env(&base);
    if let Err(e) = std::env::set_current_dir(&dir) {
        return chat.notice(format!("cannot enter {shown}: {e}"));
    }
    chat.context = session::ContextLoader::from_process();
    let mut entries = crate::plugin_cmds::tui_command_entries(chat.context.plugins());
    entries.extend(crate::plugin_cmds::tui_installable_entries());
    chat.catalog.reset_plugin_entries(entries);
    chat.cwd = Some(dir);
    chat.notice(format!("now working in {shown}: this session's folder"));
    for line in context_notices(&chat.context) {
        chat.notice(line);
    }
}

/// Where `/resume` has to move to: nowhere when already there, a message when the folder is gone.
fn session_folder_move(
    folder: &str,
    base: &std::path::Path,
) -> Result<Option<std::path::PathBuf>, String> {
    let p = std::path::Path::new(folder);
    if !p.is_absolute() {
        return Ok(None);
    }
    match p.canonicalize() {
        Ok(d) if d.is_dir() => Ok((!super::cwd::same_folder(base, &d)).then_some(d)),
        _ => Err(format!(
            "this session works in {folder}, which cannot be opened: its tools will fail until that folder exists again"
        )),
    }
}

/// `pipishrimp -c`: pick up this folder's most recent session instead of a fresh one.
async fn continue_latest(c: &Client, chat: &mut ChatState) {
    let list = match c.session_list().await {
        Ok(l) => l,
        Err(e) => return chat.notice(format!("could not list sessions: {e}")),
    };
    let current = chat.session_id.clone();
    let latest = list
        .iter()
        .filter(|s| {
            in_this_folder(s)
                && Some(&s.session_id) != current.as_ref()
                && !crate::session::never_used(s)
        })
        .max_by_key(|s| s.updated_at.unwrap_or(0));
    match latest {
        None => chat.notice("no earlier session for this folder; starting a new one"),
        Some(s) => match c.session_resume(&s.session_id).await {
            Ok(r) => apply_resume(chat, r),
            Err(e) => chat.notice(format!("could not resume {}: {e}", s.session_id)),
        },
    }
}

/// `/research run|status|stop`: drive the loop as a child process so its output streams
/// into the transcript while the chat stays usable.
fn research_command(arg: &str, chat: &mut ChatState, svc: &Services) {
    use crate::research as r;
    let repo = match std::env::current_dir()
        .map_err(anyhow::Error::from)
        .and_then(|d| r::git::toplevel(&d))
    {
        Ok(p) => p,
        Err(e) => return chat.notice(format!("research: {e}")),
    };
    match arg {
        "status" => chat.notice(r::status_text(&repo).trim_end().to_string()),
        "stop" => match *svc.research.lock().unwrap() {
            #[cfg(unix)]
            Some(pid) => {
                // SIGINT = "finish the current experiment, then stop".
                unsafe { libc::kill(pid as i32, libc::SIGINT) };
                chat.notice("research: stopping (the experiment in progress is discarded)...");
            }
            _ => chat.notice("research: nothing is running"),
        },
        "run" => {
            if svc.research.lock().unwrap().is_some() {
                return chat.notice("research: already running (/research stop to end it)");
            }
            if let Err(e) = r::load_brief(&repo) {
                return chat.notice(format!(
                    "research: {e}\nrun /research (no argument) to plan one with the agent"
                ));
            }
            let exe = match std::env::current_exe() {
                Ok(e) => e,
                Err(e) => return chat.notice(format!("research: {e}")),
            };
            let mut cmd = tokio::process::Command::new(exe);
            cmd.args(["research", "run"])
                .current_dir(&repo)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true);
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => return chat.notice(format!("research: could not start: {e}")),
            };
            *svc.research.lock().unwrap() = child.id();
            chat.notice("research: started in the background (/research status, /research stop)");
            let tx = svc.int_tx.clone();
            let slot = svc.research.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncBufReadExt, BufReader};
                let out = child.stdout.take().map(|s| BufReader::new(s).lines());
                let err = child.stderr.take().map(|s| BufReader::new(s).lines());
                let tx2 = tx.clone();
                let a = async move {
                    if let Some(mut l) = out {
                        while let Ok(Some(line)) = l.next_line().await {
                            let _ = tx2.send(Internal::Note(format!("research: {line}")));
                        }
                    }
                };
                let tx3 = tx.clone();
                let b = async move {
                    if let Some(mut l) = err {
                        while let Ok(Some(line)) = l.next_line().await {
                            let _ = tx3.send(Internal::Note(format!("research: {line}")));
                        }
                    }
                };
                tokio::join!(a, b);
                let code = child.wait().await.ok().and_then(|s| s.code());
                *slot.lock().unwrap() = None;
                let _ = tx.send(Internal::Note(format!(
                    "research: finished (exit {})",
                    code.map(|c| c.to_string())
                        .unwrap_or_else(|| "signal".into())
                )));
            });
        }
        other => chat.notice(format!(
            "research: unknown option `{other}` (run, status, stop)"
        )),
    }
}

/// Where `/export [file]` writes: in the working folder unless the name says otherwise.
fn export_path(
    arg: Option<String>,
    session: Option<&str>,
    dir: &std::path::Path,
    home: Option<&std::path::Path>,
) -> Result<std::path::PathBuf, String> {
    let name = arg.unwrap_or_else(|| {
        let sid: String = session.unwrap_or("chat").chars().take(8).collect();
        format!("pipishrimp-{sid}.md")
    });
    super::cwd::join(&name, dir, home)
}

/// The `/diff` argument as git gets it: git does not expand `~`.
fn diff_target(
    arg: Option<String>,
    dir: &std::path::Path,
    home: Option<&std::path::Path>,
) -> Result<Option<String>, String> {
    match arg {
        Some(a) if a == "~" || a.starts_with("~/") => {
            super::cwd::join(&a, dir, home).map(|p| Some(p.to_string_lossy().into_owned()))
        }
        other => Ok(other),
    }
}

/// Returns true to quit.
#[allow(clippy::too_many_arguments)]
async fn handle_action(
    action: Action,
    chat: &mut ChatState,
    client: &mut Option<Client>,
    events: &mut Option<EventRx>,
    mode: &mut Mode,
    launcher: &dyn CoreLauncher,
    store: &dyn SecretStore,
    svc: &Services,
) -> bool {
    match action {
        Action::None | Action::Redraw => {}
        Action::Quit | Action::Command(Command::Quit) => return true,
        Action::Cancel => {
            if chat.goal.take().is_some() {
                chat.notice("goal dropped (cancelled)");
            }
            if let (Some(c), Some(sid)) = (client.clone(), chat.session_id.clone()) {
                // A compaction's id is empty: a cancel that arrives after it ended then matches
                // nothing, so it cannot stop the workers or a turn started since.
                let tid = if chat.compacting {
                    Some(String::new())
                } else {
                    chat.turn_id.clone()
                };
                tokio::spawn(async move {
                    let _ = c.turn_cancel(&sid, tid).await;
                });
            }
        }
        Action::CancelAgent(id) => {
            if let Some(c) = client.clone() {
                tokio::spawn(async move {
                    let _ = c.agent_cancel(&id).await;
                });
            }
        }
        Action::Permission(id, d) => {
            if let Some(c) = client.clone() {
                tokio::spawn(async move {
                    let _ = c.permission_respond(&id, d).await;
                });
            }
        }
        Action::Offer(effect) => handle_offer_effect(effect, chat, client, svc).await,
        Action::OrchSync(s) => sync_orchestrator(chat, client.as_ref(), &s).await,
        Action::Submit(text) => {
            // Nothing to send to: the message stays in the input (and in Up) to send again.
            if client.is_none() || chat.session_id.is_none() {
                chat.history.push(&text);
                restore_draft(chat, &text);
            }
            send_user_turn(chat, client, &text, &text).await
        }
        Action::Steer(text) => {
            // `@path` is only expanded when a turn is sent: such a message waits for the next one.
            let cwd = chat
                .cwd
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_default();
            let mentions = !super::mentions::mentioned(&text, &cwd).is_empty();
            // A goal turn's answer is checked for "GOAL MET": a follow-up in the same turn would
            // hide it, so during a goal messages wait in the queue.
            let accepted = !mentions
                && !chat.compacting
                && chat.goal.is_none()
                && match (client.as_ref(), chat.session_id.clone()) {
                (Some(c), Some(sid)) => c.turn_inject(&sid, &text).await.unwrap_or(false),
                _ => false,
            };
            chat.steered(text, accepted);
            if mentions {
                chat.notice("queued: sent with its attachment when the turn ends");
            }
        }
        Action::Shell(cmd) => {
            let dir = chat
                .cwd
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_default();
            // Off the event loop: the chat stays responsive and Ctrl-C can stop it.
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            chat.shell_running = Some((cmd.clone(), stop.clone()));
            let tx = svc.int_tx.clone();
            tokio::task::spawn_blocking(move || {
                let (out, code) = run_user_shell(&dir, &cmd, &stop);
                let _ = tx.send(Internal::ShellDone(cmd, out, code));
            });
        }
        Action::Command(cmd) => match cmd {
            Command::Help => {
                let t = super::state::help_text(&chat.catalog);
                chat.notice(t);
            }
            Command::Context => {
                chat.context.refresh();
                let t = chat.context.describe();
                chat.notice(t);
            }
            Command::Plugins => {
                let t = crate::plugin_cmds::plugins_summary();
                chat.notice(t);
            }
            Command::Research(None) => {
                // The brief is written under .pipishrimp/: keep it out of `git status` from the start.
                let repo = std::env::current_dir()
                    .map_err(anyhow::Error::from)
                    .and_then(|d| crate::research::git::toplevel(&d))
                    .ok();
                if let Some(repo) = &repo {
                    let _ = crate::research::git::exclude_state_dir(repo);
                }
                if chat.busy {
                    chat.notice("a turn is running: /research when it is done");
                } else {
                    let prompt = crate::research::ideation_prompt(repo.as_deref());
                    send_user_turn(chat, client, "/research", &prompt).await;
                }
            }
            Command::Research(Some(arg)) => research_command(&arg, chat, svc),
            Command::Orchestrate(None) => orchestrate_setup(chat, client.as_ref(), store).await,
            Command::Orchestrate(arg) => orchestrate(arg, chat, client.as_ref(), store, true).await,
            Command::OrchestrateStatus => {
                let t = chat.orch_status_text();
                chat.notice(t);
            }
            Command::OrchestrateProfile(cmd) => {
                orchestrate_profile(cmd, chat, client.as_ref()).await
            }
            Command::OrchestrateModel { worker, model } => {
                orchestrate_model(worker, model, chat, client.as_ref()).await
            }
            Command::Agents { list } => {
                if let (Some(c), Some(sid)) = (client.as_ref(), chat.session_id.clone()) {
                    if let Ok(l) = c.agent_list(&sid).await {
                        chat.agents.sync(&l);
                    }
                }
                if chat.agents.workers.is_empty() && !chat.agents.enabled() {
                    chat.notice(
                        "no worker agents in this session (turn orchestrator mode on with /orchestrate on)",
                    );
                } else if chat.agents.workers.is_empty() && list {
                    chat.notice("no worker agents yet; ask for something that can run in parallel");
                } else if list {
                    let t = chat.agents.describe();
                    chat.notice(t);
                } else {
                    chat.agents.hidden = !chat.agents.hidden;
                    chat.agents.collapsed = false;
                    if chat.agents.hidden {
                        chat.agents.focused = false;
                        chat.notice("agents panel hidden (/agents shows it again)");
                    }
                }
            }
            // Saving a provider starts a new session: the running turn or workers would be
            // left behind, as with /new. (Workers of a lost core do not count.)
            Command::Provider if chat.busy => chat.notice(
                "a turn is running: cancel it (Esc or Ctrl-C) or wait, then switch sessions",
            ),
            Command::Provider if client.is_some() && chat.agents.running_count() > 0 => {
                chat.notice(
                    "workers are still running: wait for them or stop them in the agents view, then switch sessions",
                )
            }
            Command::Provider => *mode = Mode::Onboard(Box::new(OnboardState::from_process_env())),
            Command::Retry => {
                if client.is_some() {
                    chat.notice("already connected");
                } else {
                    match try_resolve(store) {
                        Ok(r) => {
                            reload_saved_settings(chat);
                            connect(launcher, chat, client, events, Some(&r)).await
                        }
                        Err(e) => chat.notice(format!("still not ready: {e}\n  fix it, then type /retry (or /provider to reconfigure)")),
                    }
                }
            }
            // Only reached when there is nothing to pick from (the picker opens otherwise).
            Command::Model(None) => chat.notice(format!(
                "model: {}  (no model list yet: set up a provider with /provider, or type /model <id>)",
                chat.model.as_deref().unwrap_or("(default)")
            )),
            // Enter on the picker's "current" entry: nothing to switch, and the provider's own
            // default is not pinned into the config.
            Command::Model(Some(id)) if chat.model.as_deref() == Some(id.as_str()) => {
                chat.notice(format!("already using {id}{}", pinned_model_note(chat)))
            }
            // The running turn keeps its model: switching now would price it at the new one.
            Command::Model(Some(_)) if chat.busy => {
                chat.notice("a turn is running: /model when it is done")
            }
            Command::Model(Some(id)) => {
                // With a main-agent model saved in /orchestrate, requests (and so the price) do
                // not follow.
                if pinned_main_model(chat).is_none() {
                    chat.set_price(price_of(&id), cache_price_of(&id));
                    // Drop the previous model's resolved id so status/usage/export update
                    // immediately.
                    chat.usage.model = None;
                }
                chat.model = Some(id.clone());
                // Non-secret setting only; the API key is never touched here.
                let saved = match onboarding::config::load() {
                    Ok(Some(mut cfg)) => {
                        cfg.model = Some(id.clone());
                        onboarding::config::save(&cfg).is_ok()
                    }
                    _ => false,
                };
                let what = if saved {
                    format!("model set to {id} (saved as your default)")
                } else {
                    format!("model set to {id} for this session")
                };
                chat.notice(format!("{what}{}", pinned_model_note(chat)));
            }
            Command::Effort(None) => {
                // What is actually sent: the chosen level, else PIPISHRIMP_EFFORT, else
                // pipishrimp's per-model default, else the model's own.
                let env = config::env_effort();
                let effective = pipishrimp_engine::claude::http::request_builder::pick_effort(
                    chat.effort.as_deref(),
                    env.as_deref(),
                    chat.model.as_deref().unwrap_or(""),
                );
                let source = if chat.effort.is_some() {
                    "set with /effort"
                } else if env.is_some() {
                    "from PIPISHRIMP_EFFORT"
                } else if effective.is_some() {
                    "pipishrimp's default for this model"
                } else {
                    "the model's own default"
                };
                chat.notice(format!(
                    "effort: {} ({source})  choices: {} default",
                    effective.as_deref().unwrap_or("model default"),
                    config::EFFORTS.join(" ")
                ))
            }
            Command::Effort(Some(level))
                if level == "default" || config::EFFORTS.contains(&level.as_str()) =>
            {
                let effort = (level != "default").then(|| level.clone());
                chat.effort = effort.clone();
                // Non-secret setting only; the API key is never touched here.
                let saved = match onboarding::config::load() {
                    Ok(Some(mut cfg)) => {
                        cfg.effort = effort;
                        onboarding::config::save(&cfg).is_ok()
                    }
                    _ => false,
                };
                let what = if level == "default" {
                    "effort reset to the model's default".to_string()
                } else {
                    format!("effort set to {level}")
                };
                chat.notice(if saved {
                    format!("{what} (saved as your default)")
                } else {
                    format!("{what} for this session")
                });
            }
            Command::Effort(Some(level)) => chat.notice(format!(
                "unknown effort {level:?}; choices: {} default",
                config::EFFORTS.join(" ")
            )),
            Command::Unknown(t) => {
                // A plugin slash command (`/review args` or `/plugin:review args`) expands to a
                // prompt template that is sent as a normal turn; the transcript shows what was typed.
                if let Some(exp) = chat.context.plugins().expand_command(&t) {
                    if chat.busy {
                        chat.notice("a turn is in progress (Ctrl-C to cancel)");
                        restore_draft(chat, &t);
                    } else {
                        chat.notice(exp.notice);
                        send_user_turn(chat, client, &t, &exp.prompt).await;
                    }
                } else {
                    // An unknown command an uninstalled plugin is known to provide: offer it (once
                    // per plugin and session, never when dismissed). Nothing is fetched yet.
                    let offered = match crate::plugin_cmds::process_suggest_ctx() {
                        Some(ctx) => chat.offer_for_unknown(&t, &ctx),
                        None => false,
                    };
                    if !offered {
                        let m = chat.catalog.unknown_message(&t);
                        chat.notice(m);
                    }
                }
            }
            Command::Goal(None) => match &chat.goal {
                Some(g) => chat.notice(format!(
                    "goal: {} (turn {}/{}; /goal clear drops it)",
                    g.text,
                    g.turns,
                    crate::goal::MAX_TURNS
                )),
                None => chat.notice("no goal set. /goal <condition> works until the condition holds."),
            },
            Command::Goal(Some(text)) => {
                if chat.busy {
                    chat.notice("a turn is in progress (Ctrl-C to cancel)");
                    restore_draft(chat, &format!("/goal {text}"));
                } else {
                    chat.goal = Some(super::state::GoalState { text: text.clone(), turns: 1 });
                    let prompt = crate::goal::first_prompt(None, &text);
                    send_user_turn(chat, client, &format!("/goal {text}"), &prompt).await;
                }
            }
            Command::GoalClear => {
                let had = chat.goal.take().is_some();
                chat.notice(if had { "goal cleared (the current turn, if any, finishes)" } else { "no goal set" });
            }
            Command::Usage => {
                let r = chat.usage_report();
                chat.blocks.push(super::state::Block::Usage(r));
            }
            Command::Mode(arg) => chat.mode_command(arg.as_deref()),
            Command::Init => {
                if chat.busy {
                    chat.notice("a turn is running: /init when it is done");
                } else {
                    send_user_turn(chat, client, "/init", super::state::INIT_PROMPT).await;
                }
            }
            Command::Undo => {
                if chat.busy {
                    chat.notice("a turn is running: /undo when it is done");
                } else if let (Some(c), Some(sid)) = (client.as_ref(), chat.session_id.clone()) {
                    match c.session_undo(&sid).await {
                        Ok(r) => chat.undone(&r),
                        Err(e) => chat.notice(format!("/undo failed: {e}")),
                    }
                } else {
                    let m = chat.not_connected_text();
                    chat.notice(m);
                }
            }
            Command::Export(arg) => {
                let dir = chat
                    .cwd
                    .clone()
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_default();
                let home = super::cwd::home_dir();
                let sid = chat.session_id.as_deref();
                let path = match export_path(arg, sid, &dir, home.as_deref()) {
                    Ok(p) => p,
                    Err(e) => {
                        chat.notice(format!("could not export: {e}"));
                        return false;
                    }
                };
                let (text, partial) = export_text(chat, client.as_ref()).await;
                match std::fs::write(&path, text) {
                    Ok(()) => chat.notice(format!(
                        "saved the conversation to {}{}",
                        path.display(),
                        partial
                            .map(|why| format!(" (earlier messages omitted or shortened: {why})"))
                            .unwrap_or_default()
                    )),
                    Err(e) => chat.notice(format!("could not write {}: {e}", path.display())),
                }
            }
            Command::Diff(arg) => {
                let dir = chat
                    .cwd
                    .clone()
                    .or_else(|| std::env::current_dir().ok())
                    .unwrap_or_default();
                let home = super::cwd::home_dir();
                let arg = match diff_target(arg, &dir, home.as_deref()) {
                    Ok(a) => a,
                    Err(e) => {
                        chat.notice(format!("/diff: {e}"));
                        return false;
                    }
                };
                match super::diffview::view(&dir, arg.as_deref()) {
                    super::diffview::DiffView::Text(t) => chat.notice(t),
                    super::diffview::DiffView::Patch(p) => {
                        chat.blocks.push(super::state::Block::Diff(p));
                    }
                }
            }
            Command::Mouse(None) => {
                let t = chat.mouse_text();
                chat.notice(t);
            }
            Command::Mouse(Some(on)) => {
                term::set_mouse_capture(on);
                let t = chat.set_mouse(on);
                chat.notice(t);
            }
            Command::Cd(req) => change_folder(req, chat, client).await,
            Command::Quit => return true,
            other => {
                let Some(c) = client.clone() else {
                    let m = chat.not_connected_text();
                    chat.notice(m);
                    return false;
                };
                match other {
                    Command::Sessions | Command::SessionsAll => match c.session_list().await {
                        Ok(list) if list.is_empty() => chat.notice("no sessions"),
                        Ok(list) => {
                            chat.set_sessions(
                                list.iter().map(|s| (s.session_id.clone(), s.title.clone().unwrap_or_default())).collect(),
                            );
                            let all = matches!(other, Command::SessionsAll);
                            let shown = session_lines(&list, all, 15);
                            if shown.is_empty() {
                                chat.notice("no sessions for this folder (/sessions all lists every folder)");
                            }
                            for line in shown {
                                chat.notice(line);
                            }
                        }
                        Err(e) => chat.blocks.push(super::state::Block::Error(e.to_string())),
                    },
                    Command::Compact(focus) => match chat.session_id.clone() {
                        _ if chat.busy => chat.notice("cannot compact while a turn is running"),
                        None => chat.notice("no active session"),
                        Some(sid) => {
                            chat.notice("compacting context...");
                            chat.compaction_started();
                            // Off the event loop: it is a whole model request, and Esc/Ctrl-C
                            // must reach the core meanwhile.
                            let (c, tx, model) = (c.clone(), svc.int_tx.clone(), chat.model.clone());
                            tokio::spawn(async move {
                                let r = c
                                    .session_compact(&sid, focus, model)
                                    .await
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(Internal::Compacted(sid, r));
                            });
                        }
                    },
                    // Leaving a session while its turn runs would leave that turn working out of
                    // sight, with its permission requests never shown.
                    Command::Resume(_) | Command::New if chat.busy => chat.notice(
                        "a turn is running: cancel it (Esc or Ctrl-C) or wait, then switch sessions",
                    ),
                    Command::Resume(_) | Command::New if chat.agents.running_count() > 0 => {
                        chat.notice(
                            "workers are still running: wait for them or stop them in the agents view, then switch sessions",
                        )
                    }
                    // Resuming an empty current session would discard the session itself.
                    Command::Resume(id) if chat.session_id.as_deref() == Some(id.as_str()) => {
                        chat.notice("already in this session")
                    }
                    Command::Resume(id) => {
                        match c.session_resume(&id).await {
                            Ok(r) => {
                                let folder = r.session.as_ref().and_then(|s| s.project_folder.clone());
                                apply_resume(chat, r);
                                if let Some(f) = folder {
                                    follow_session_folder(chat, &f);
                                }
                            }
                            Err(e) => chat.blocks.push(super::state::Block::Error(e.to_string())),
                        }
                        flush_discards(&c, chat).await;
                    }
                    Command::Rename(title) => match chat.session_id.clone() {
                        None => chat.notice("no active session"),
                        Some(sid) => match c.session_rename(&sid, &title).await {
                            Ok(()) => chat.notice(format!("session renamed to \"{title}\"")),
                            Err(e) => chat.blocks.push(super::state::Block::Error(e.to_string())),
                        },
                    },
                    Command::Delete(id) => {
                        if chat.session_id.as_deref() == Some(id.as_str()) {
                            chat.notice("this is the current session: /new first, then delete it");
                        } else if chat.pending_delete.as_deref() != Some(id.as_str()) {
                            let label = match c.session_list().await {
                                Ok(l) => l
                                    .into_iter()
                                    .find(|s| s.session_id == id)
                                    .map(|s| s.title.unwrap_or_default()),
                                Err(_) => None,
                            };
                            match label {
                                None => chat.notice(format!("no session {id}")),
                                Some(t) => {
                                    chat.pending_delete = Some(id.clone());
                                    chat.notice(format!(
                                        "/delete {id} removes \"{t}\" and its messages for good. Run the same command again to confirm."
                                    ));
                                }
                            }
                        } else {
                            chat.pending_delete = None;
                            match c.session_delete(&id).await {
                                Ok(()) => chat.notice(format!("deleted {id}")),
                                Err(e) => chat.blocks.push(super::state::Block::Error(e.to_string())),
                            }
                        }
                    }
                    Command::New => {
                        let params = SessionCreateParams {
                            model: chat.model.clone(),
                            project_folder: chat.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
                            ..Default::default()
                        };
                        match c.session_create(params).await {
                            Ok(r) => {
                                if let Some(old) = chat.empty_new_session.take() {
                                    chat.discard.push(old);
                                }
                                chat.empty_new_session = Some(r.session_id.clone());
                                chat.reset_session(r.session_id);
                                flush_discards(&c, chat).await;
                            }
                            Err(e) => chat.blocks.push(super::state::Block::Error(e.to_string())),
                        }
                    }
                    _ => {}
                }
            }
        },
    }
    let _ = store;
    false
}

/// Carry out what the offer state machine asked for.
async fn handle_offer_effect(
    effect: OfferEffect,
    chat: &mut ChatState,
    client: &Option<Client>,
    svc: &Services,
) {
    match &effect {
        OfferEffect::None => {}
        OfferEffect::Fetch { .. } | OfferEffect::Install(_) => {
            spawn_effect(&effect, &svc.installer, &svc.offer_tx)
        }
        OfferEffect::Dismiss { plugin } => {
            if let Some(paths) = pipishrimp_plugins::Paths::from_env() {
                if let Err(e) = pipishrimp_plugins::suggest::dismiss(&paths, plugin) {
                    chat.notice(format!("could not remember that choice: {e}"));
                }
            }
            // Its commands leave the menu with the "no".
            let mut entries = crate::plugin_cmds::tui_command_entries(chat.context.plugins());
            entries.extend(crate::plugin_cmds::tui_installable_entries());
            chat.catalog.reset_plugin_entries(entries);
        }
        OfferEffect::Installed { input } => {
            // New commands and skills work now, without a restart: reload the registry, extend the
            // autocomplete catalog (the next turn's system prompt picks up the skills block), and
            // run what the user originally typed.
            let reg = crate::plugin_cmds::load_registry();
            match chat.after_install(reg, input) {
                AfterInstall::Run { notice, prompt } => {
                    chat.notice(notice);
                    send_user_turn(chat, client, input, &prompt).await;
                }
                AfterInstall::Busy(cmd) => chat.notice(format!(
                    "plugin installed; a turn is in progress, run {cmd} again when it finishes"
                )),
                AfterInstall::Missing(cmd) => chat.notice(format!(
                    "plugin installed, but {cmd} did not become available (see /plugins)"
                )),
            }
        }
    }
}

/// `/orchestrate [on|off]`: switch the mode for this and future sessions.
async fn orchestrate(
    arg: Option<bool>,
    chat: &mut ChatState,
    client: Option<&Client>,
    store: &dyn SecretStore,
    with_hint: bool,
) {
    let on = arg.unwrap_or(!chat.agents.enabled());
    // Keep whatever else the user saved under [orchestrator].
    let mut settings = config::load()
        .ok()
        .flatten()
        .and_then(|c| c.orchestrator)
        .unwrap_or_default();
    settings.enabled = on;
    let mut suggested = None;
    if on && settings.default_worker_model.is_none() {
        if let Ok(r) = try_resolve(store) {
            if r.provider.id == "anthropic" {
                let fetch = validate::fetch_models(r.provider.style, &r.base_url, &r.api_key);
                if let Ok(Ok(list)) = tokio::time::timeout(Duration::from_secs(4), fetch).await {
                    suggested =
                        crate::orchestrator::apply_suggestion(&mut settings, r.provider.id, &list);
                }
            }
        }
    }
    let hint = if on && with_hint {
        crate::orchestrator::take_worker_hint(&mut settings)
    } else {
        None
    };
    let saved = push_orchestrator(chat, client, &settings).await;
    let workers = match (&suggested, &settings.default_worker_model) {
        (Some(m), _) => {
            format!("workers on {m} (suggested, the cheapest-looking model your key lists)")
        }
        (None, Some(m)) => format!("workers on {m}"),
        (None, None) => "workers use the same model (choose one with /orchestrate worker)".into(),
    };
    chat.notice(if on {
        format!(
            "orchestrator mode on: the model delegates work to parallel agents; {workers}{}{}",
            if saved { "" } else { " (this session only)" },
            hint.map(|h| format!("\n{h}")).unwrap_or_default()
        )
    } else {
        orchestrator_off_notice(chat.agents.running_count(), saved)
    });
}

fn orchestrator_off_notice(running: usize, saved: bool) -> String {
    let mut notice = format!(
        "orchestrator mode off{}",
        if saved { "" } else { " (this session only)" }
    );
    if running > 0 {
        notice.push_str(&format!(
            "; {running} running worker(s) continue, and their results come with your next message"
        ));
    }
    notice
}

/// Updates the in-memory config, tells the core and saves `settings` (never the API key).
/// Returns whether the file was written.
async fn push_orchestrator(
    chat: &mut ChatState,
    client: Option<&Client>,
    settings: &config::OrchestratorSettings,
) -> bool {
    sync_orchestrator(chat, client, settings).await;
    config::save_orchestrator(settings.clone())
}

/// The main-agent model saved with `/orchestrate`: while the mode is on, the core uses it
/// instead of the session's model.
fn pinned_main_model(chat: &ChatState) -> Option<String> {
    let cfg = &chat.agents.cfg;
    cfg.orchestrator_model.clone().filter(|_| cfg.enabled)
}

/// What `/model` adds when the main agent will not follow it.
fn pinned_model_note(chat: &ChatState) -> String {
    pinned_main_model(chat).map_or_else(String::new, |m| {
        format!(
            "\nthe main agent still uses {m} while orchestrator mode is on; \
             `/orchestrate main none` (or Delete in the panel) makes it follow /model"
        )
    })
}

/// Updates the in-memory config and tells the core (no file write).
async fn sync_orchestrator(
    chat: &mut ChatState,
    client: Option<&Client>,
    settings: &config::OrchestratorSettings,
) {
    let was_pinned = pinned_main_model(chat).is_some();
    chat.agents.cfg = settings.to_protocol();
    chat.agents.clamp_selection();
    // The main agent follows the session model again: price it as that one.
    if was_pinned && pinned_main_model(chat).is_none() {
        if let Some(m) = chat.model.clone() {
            chat.set_price(price_of(&m), cache_price_of(&m));
            chat.usage.model = None;
        }
    }
    if let Some(c) = client {
        match c.config_set_orchestrator(&chat.agents.cfg).await {
            Ok(()) => {}
            Err(ClientError::Rpc(e))
                if e.code == pipishrimp_protocol::error_code::METHOD_NOT_FOUND =>
            {
                chat.notice("this core does not support orchestrator mode yet");
            }
            Err(e) => chat.blocks.push(super::state::Block::Error(e.to_string())),
        }
    }
}

fn saved_orchestrator() -> config::OrchestratorSettings {
    crate::orchestrator::saved()
}

/// Bare `/orchestrate`: turns the mode on (never off), then opens the model panel.
/// Not while a turn is running.
async fn orchestrate_setup(chat: &mut ChatState, client: Option<&Client>, store: &dyn SecretStore) {
    if chat.busy {
        chat.notice("a turn is in progress (Ctrl-C to cancel)");
        return;
    }
    if !chat.agents.enabled() {
        // The panel is the invitation: no separate one-time tip on this path.
        orchestrate(Some(true), chat, client, store, false).await;
    }
    chat.orch_open();
}

/// `/orchestrate profile ...`: list, or change the named workers (saved at once, sent to the core).
async fn orchestrate_profile(
    cmd: crate::orchestrator::ProfileCmd,
    chat: &mut ChatState,
    client: Option<&Client>,
) {
    use crate::orchestrator::{apply_profile, profiles_text, ProfileCmd};
    let mut settings = saved_orchestrator();
    match &cmd {
        ProfileCmd::List => chat.notice(format!("worker profiles:\n{}", profiles_text(&settings))),
        ProfileCmd::Bad(usage) => chat.notice(usage.clone()),
        _ => match apply_profile(&mut settings, &cmd) {
            Ok(text) => {
                let saved = push_orchestrator(chat, client, &settings).await;
                chat.notice(format!(
                    "{text}{}",
                    if saved { "" } else { " (this session only)" }
                ));
                chat.orch_refresh_marks();
            }
            Err(e) => chat.notice(format!("/orchestrate profile: {e}")),
        },
    }
}

/// `/orchestrate main|worker [id]`: with an id set it; without, put the role in the input so the
/// model popup (live list, built-in suggestions on failure) is the picker: Enter applies, Esc cancels.
async fn orchestrate_model(
    worker: bool,
    model: Option<String>,
    chat: &mut ChatState,
    client: Option<&Client>,
) {
    let role = if worker { "worker" } else { "main" };
    let Some(id) = model else {
        chat.orch_refresh_marks();
        chat.input.set(&format!("/orchestrate {role} "));
        chat.notice(format!(
            "pick the {} model: Up/Down choose, Enter applies, Esc cancels{}",
            if worker {
                "sub-agent (worker)"
            } else {
                "main agent"
            },
            if chat.model_source.is_some() {
                " (your key's models load in the background; built-in suggestions until then)"
            } else {
                " (no key to list models with: built-in suggestions; type any id)"
            }
        ));
        return;
    };
    let mut settings = saved_orchestrator();
    match crate::orchestrator::choose_model(&mut settings, worker, &id) {
        Ok(text) => {
            let saved = push_orchestrator(chat, client, &settings).await;
            chat.notice(format!(
                "{text}{}",
                if saved { "" } else { " (this session only)" }
            ));
            chat.orch_refresh_marks();
        }
        Err(e) => chat.notice(format!("/orchestrate {role}: {e}")),
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    #[tokio::test]
    async fn startup_notices_survive_the_first_connect_once() {
        let launcher = crate::demo::DemoLauncher { speed: 0.0 };
        let notice = "context: ./AGENTS.md (1.2 KiB)";
        // As `run` sets it up: pushed at start, kept for the first connect.
        let mut chat = ChatState {
            startup_notices: vec![notice.into()],
            ..Default::default()
        };
        chat.notice(notice);
        let (mut client, mut events) = (None, None);
        let count = |c: &ChatState| {
            c.blocks
                .iter()
                .filter(|b| matches!(b, super::super::state::Block::Notice(t) if t == notice))
                .count()
        };
        connect(&launcher, &mut chat, &mut client, &mut events, None).await;
        assert!(chat.session_id.is_some(), "{:?}", chat.blocks);
        assert_eq!(count(&chat), 1);
        // A later session start does not bring them back.
        chat.reset_session("s2".into());
        client = None;
        connect(&launcher, &mut chat, &mut client, &mut events, None).await;
        assert_eq!(count(&chat), 0);
    }

    #[tokio::test]
    async fn bare_orchestrate_turns_on_never_off_and_opens_the_panel() {
        use crate::onboarding::secrets::MemorySecretStore;
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        // A suggested default is already stored, so no model list is fetched (no network).
        config::save(&config::Config {
            provider: Some("anthropic".into()),
            orchestrator: Some(config::OrchestratorSettings {
                default_worker_model: Some("haiku-s".into()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let store = MemorySecretStore::default();
        // A running turn: notice only, nothing opens or changes.
        let mut chat = ChatState {
            busy: true,
            ..Default::default()
        };
        orchestrate_setup(&mut chat, None, &store).await;
        assert!(!chat.agents.enabled() && chat.orch_panel.is_none());
        assert!(format!("{:?}", chat.blocks).contains("a turn is in progress"));
        // Idle and off: it turns on and the panel opens, the input untouched.
        chat.busy = false;
        orchestrate_setup(&mut chat, None, &store).await;
        assert!(chat.agents.enabled() && saved_orchestrator().enabled);
        assert!(chat.orch_panel.is_some() && chat.input.is_empty());
        assert!(!saved_orchestrator().worker_hint_shown);
        // Already on: it never switches off, it just opens the panel again.
        chat.orch_panel = None;
        orchestrate_setup(&mut chat, None, &store).await;
        assert!(chat.agents.enabled() && saved_orchestrator().enabled);
        assert!(chat.orch_panel.is_some());
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
    }

    #[tokio::test]
    async fn orchestrate_model_choices_persist_and_the_hint_shows_once() {
        // Temp config dir (thread-local); the keychain is never touched: no store is used.
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        config::save(&config::Config {
            provider: Some("anthropic".into()),
            ..Default::default()
        })
        .unwrap();
        let mut chat = ChatState::default();
        let last = |c: &ChatState| match c.blocks.last() {
            Some(super::super::state::Block::Notice(n)) => n.clone(),
            _ => String::new(),
        };
        // No id: the role goes into the input so the model popup is the picker.
        orchestrate_model(true, None, &mut chat, None).await;
        assert_eq!(chat.input.text(), "/orchestrate worker ");
        assert!(saved_orchestrator().default_worker_model.is_none());
        // An id applies, persists and names role and model.
        orchestrate_model(true, Some("cheap-1".into()), &mut chat, None).await;
        assert!(last(&chat).contains("worker") && last(&chat).contains("cheap-1"));
        orchestrate_model(false, Some("big-1".into()), &mut chat, None).await;
        assert!(last(&chat).contains("main agent") && last(&chat).contains("big-1"));
        orchestrate_model(false, Some("bad id".into()), &mut chat, None).await;
        let s = saved_orchestrator();
        assert_eq!(s.default_worker_model.as_deref(), Some("cheap-1"));
        assert_eq!(s.orchestrator_model.as_deref(), Some("big-1"));
        assert!(s.worker_model_chosen);
        let wire = config::load_orchestrator();
        assert_eq!(wire.default_worker_model.as_deref(), Some("cheap-1"));
        assert_eq!(wire.orchestrator_model.as_deref(), Some("big-1"));
        assert!(chat.orch_status_text().contains("cheap-1 (your choice)"));
        // The API-key related config fields are untouched.
        assert_eq!(
            config::load().unwrap().unwrap().provider.as_deref(),
            Some("anthropic")
        );
        // One-time hint: shown by the first take, recorded in the config, then never again.
        let mut fresh = saved_orchestrator();
        fresh.worker_model_chosen = false;
        fresh.default_worker_model = None;
        fresh.orchestrator_model = None;
        assert!(crate::orchestrator::take_worker_hint(&mut fresh).is_some());
        assert!(config::save_orchestrator(fresh));
        assert!(saved_orchestrator().worker_hint_shown);
        let mut again = saved_orchestrator();
        assert!(crate::orchestrator::take_worker_hint(&mut again).is_none());
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
    }
    use crate::client::SessionSummary;

    #[test]
    fn switching_the_orchestrator_off_says_what_happens_to_running_workers() {
        assert_eq!(orchestrator_off_notice(0, true), "orchestrator mode off");
        let n = orchestrator_off_notice(2, true);
        assert!(n.contains("2 running worker(s) continue") && n.contains("next message"));
    }

    fn s(id: &str, title: Option<&str>, updated: i64, folder: Option<&str>) -> SessionSummary {
        SessionSummary {
            session_id: id.into(),
            title: title.map(Into::into),
            created_at: None,
            updated_at: Some(updated),
            project_folder: folder.map(Into::into),
        }
    }

    #[test]
    fn home_hint_only_for_exactly_the_home_folder() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        std::fs::create_dir(home.join("proj")).unwrap();
        assert!(startup_home_hint(Some(&home), Some(&home)));
        assert!(!startup_home_hint(Some(&home.join("proj")), Some(&home)));
        assert!(!startup_home_hint(Some(&home), None));
        assert!(!startup_home_hint(None, Some(&home)));
        assert!(super::super::cwd::HOME_HINT.starts_with("You are in your home folder."));
    }

    #[test]
    fn relative_config_dirs_are_pinned_before_a_chdir() {
        let base = std::path::Path::new("/start");
        assert_eq!(
            pinned(std::ffi::OsStr::new("rel-cfg"), base),
            Some(base.join("rel-cfg"))
        );
        assert_eq!(pinned(std::ffi::OsStr::new("/abs/data"), base), None);
        assert_eq!(pinned(std::ffi::OsStr::new(""), base), None);
    }

    #[tokio::test]
    async fn cd_is_refused_while_a_turn_runs() {
        let mut chat = ChatState {
            busy: true,
            ..Default::default()
        };
        let before = std::env::current_dir().unwrap();
        change_folder(
            super::super::cwd::CdRequest {
                path: "/".into(),
                create: false,
            },
            &mut chat,
            &None,
        )
        .await;
        assert_eq!(std::env::current_dir().unwrap(), before);
        assert!(
            matches!(chat.blocks.last(), Some(super::super::state::Block::Notice(m)) if m.contains("turn is running"))
        );
    }

    #[test]
    fn ages_read_naturally() {
        assert_eq!(age(1000, 1000), "just now");
        assert_eq!(age(0, 5 * 60 * 1000), "5 min ago");
        assert_eq!(age(0, 3 * 3600 * 1000), "3 h ago");
        assert_eq!(age(0, 3 * 86_400 * 1000), "3 d ago");
        assert_eq!(age(5000, 1000), "just now", "future timestamps clamp");
    }

    #[test]
    fn sessions_are_filtered_to_this_folder_newest_first() {
        let here = std::env::current_dir().unwrap();
        let here = here.to_string_lossy().to_string();
        let list = vec![
            s("a", Some("old"), 1_000, Some(&here)),
            s(
                "b",
                Some("other folder"),
                9_000,
                Some("/definitely/not/here"),
            ),
            s("c", None, 5_000, Some(&here)),
            s("d", Some("no folder"), 7_000, None),
        ];
        let mine = session_lines(&list, false, 15);
        assert_eq!(mine.len(), 2);
        assert!(mine[0].starts_with("c  (untitled)"), "{mine:?}");
        assert!(mine[1].starts_with("a  old"), "{mine:?}");
        let all = session_lines(&list, true, 15);
        assert_eq!(all.len(), 4);
        assert!(all[0].starts_with("b  other folder"), "{all:?}");
        assert_eq!(session_lines(&list, true, 2).len(), 2, "capped");
    }
}

#[cfg(test)]
mod sweep_tests {
    use super::*;
    use crate::client::SessionSummary;

    const HOUR: i64 = 60 * 60 * 1000;

    fn s(id: &str, title: &str, created: i64, updated: i64) -> SessionSummary {
        SessionSummary {
            session_id: id.into(),
            title: Some(title.into()),
            created_at: Some(created),
            updated_at: Some(updated),
            project_folder: None,
        }
    }

    #[test]
    fn only_old_untouched_default_titled_sessions_are_swept() {
        let now = 10 * HOUR;
        let list = vec![
            s("old-empty", "CLI session", HOUR, HOUR),
            s(
                "recent-empty",
                "CLI session",
                now - 5 * 60 * 1000,
                now - 5 * 60 * 1000,
            ),
            s("used", "CLI session", HOUR, HOUR + 1),
            s("named", "My project", HOUR, HOUR),
            s("current", "CLI session", HOUR, HOUR),
        ];
        let all = |_: &SessionSummary| true;
        assert_eq!(
            stale_empty_sessions(&list, now, Some("current"), all),
            vec!["old-empty"]
        );
        // sessions outside the scope (another folder) are left alone
        assert!(stale_empty_sessions(&list, now, Some("current"), |_| false).is_empty());
        // unknown timestamps are never swept
        let mut unknown = s("x", "CLI session", 0, 0);
        unknown.created_at = None;
        assert!(stale_empty_sessions(&[unknown], now, None, all).is_empty());
    }

    #[tokio::test]
    async fn profile_commands_persist_validate_and_round_trip_to_the_wire_config() {
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        config::save(&config::Config {
            provider: Some("anthropic".into()),
            ..Default::default()
        })
        .unwrap();
        let mut chat = ChatState::default();
        let last = |c: &ChatState| match c.blocks.last() {
            Some(super::super::state::Block::Notice(t)) => t.clone(),
            other => format!("{other:?}"),
        };
        let run = |t: &str| super::super::state::parse_command(t).unwrap();
        for line in [
            "/orchestrate profile add tester review m-1",
            "/orchestrate profile add runner code",
            "/orchestrate profile prompt tester run the tests, then report briefly",
            "/orchestrate profile model runner m-2",
        ] {
            let Command::OrchestrateProfile(cmd) = run(line) else {
                panic!("{line}")
            };
            orchestrate_profile(cmd, &mut chat, None).await;
            assert!(
                !last(&chat).contains("usage") && !last(&chat).contains("profile:"),
                "{line}: {}",
                last(&chat)
            );
        }
        // Saved, in the TOML file and in the wire config the core receives.
        let toml = std::fs::read_to_string(dir.path().join("config.toml")).unwrap();
        assert!(
            toml.contains("[orchestrator.workerProfiles.tester]"),
            "{toml}"
        );
        let wire = config::load_orchestrator();
        wire.validate().unwrap();
        assert_eq!(wire.worker_profiles["runner"].model.as_deref(), Some("m-2"));
        assert_eq!(
            wire.worker_profiles["tester"].prompt.as_deref(),
            Some("run the tests, then report briefly")
        );
        assert_eq!(
            chat.agents.cfg.worker_profiles.len(),
            2,
            "in-memory config follows"
        );
        assert_eq!(chat.arg_data.profiles.len(), 2, "completion follows");
        // Invalid input: a notice that says why, nothing saved.
        for (line, want) in [
            ("/orchestrate profile add Bad code", "invalid name"),
            ("/orchestrate profile add review code", "clashes"),
            ("/orchestrate profile add x wizard", "unknown role"),
            ("/orchestrate profile rm ghost", "profiles: runner, tester"),
            ("/orchestrate profile add", "usage: /orchestrate profile"),
        ] {
            let Command::OrchestrateProfile(cmd) = run(line) else {
                panic!("{line}")
            };
            orchestrate_profile(cmd, &mut chat, None).await;
            assert!(last(&chat).contains(want), "{line}: {}", last(&chat));
        }
        assert_eq!(config::load_orchestrator().worker_profiles.len(), 2);
        // list prints, rm removes
        orchestrate_profile(crate::orchestrator::ProfileCmd::List, &mut chat, None).await;
        assert!(
            last(&chat).contains("profile tester: review, m-1"),
            "{}",
            last(&chat)
        );
        orchestrate_profile(
            crate::orchestrator::ProfileCmd::Rm("tester".into()),
            &mut chat,
            None,
        )
        .await;
        assert!(last(&chat).contains("removed"));
        assert_eq!(
            config::load_orchestrator()
                .worker_profiles
                .keys()
                .collect::<Vec<_>>(),
            ["runner"]
        );
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
    }
}

#[cfg(test)]
mod shell_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_bang_command_keeps_every_parts_output_and_can_be_stopped() {
        let stop = std::sync::atomic::AtomicBool::new(false);
        let dir = std::env::temp_dir();
        let (out, code) = run_user_shell(&dir, "echo one; echo two >&2; echo three | cat", &stop);
        assert_eq!((out.as_str(), code), ("one\ntwo\nthree\n", Some(0)));
        let (out, code) = run_user_shell(&dir, "printf 'x\\033[31my'; exit 4", &stop);
        assert_eq!(
            (out.as_str(), code),
            ("x[31my", Some(4)),
            "no control characters"
        );
        // A background job holding the pipe does not hold the result for long.
        let t = std::time::Instant::now();
        let (out, _) = run_user_shell(&dir, "(sleep 30; echo late) & echo now", &stop);
        assert!(out.starts_with("now"), "{out}");
        assert!(t.elapsed() < std::time::Duration::from_secs(10));
        // Ctrl-C: stopped at once, the whole group.
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let t = std::time::Instant::now();
        let (out, code) = run_user_shell(&dir, "sleep 30", &stop);
        assert!(
            out.ends_with("[stopped (Ctrl-C)]") && code.is_none(),
            "{out}"
        );
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    #[cfg(unix)]
    #[test]
    fn quitting_stops_a_running_bang_command() {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut chat = ChatState {
            shell_running: Some(("sleep 30".into(), stop.clone())),
            ..Default::default()
        };
        let dir = std::env::temp_dir();
        let stop_bg = stop.clone();
        let handle = std::thread::spawn(move || run_user_shell(&dir, "sleep 30", &stop_bg));
        std::thread::sleep(std::time::Duration::from_millis(50));
        let t = std::time::Instant::now();
        stop_running_shell(&mut chat);
        assert!(chat.shell_running.is_none());
        assert!(stop.load(std::sync::atomic::Ordering::SeqCst));
        let (out, code) = handle.join().unwrap();
        assert!(
            out.ends_with("[stopped (Ctrl-C)]") && code.is_none(),
            "{out}"
        );
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }
}

#[cfg(test)]
mod model_and_queue_tests {
    use super::*;
    use crate::onboarding::secrets::MemorySecretStore;
    use crate::tui::state::{Block, GoalState};

    #[tokio::test]
    async fn switching_model_updates_status_usage_and_export_immediately() {
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        let mut chat = ChatState {
            session_id: Some("s1".into()),
            model: Some("old-model".into()),
            ..Default::default()
        };
        chat.usage.model = Some("old-model-resolved".into());
        let (mut client, mut events) = (None, None);
        let mut mode = Mode::Chat;
        let launcher = crate::demo::DemoLauncher { speed: 0.0 };
        let store = MemorySecretStore::default();
        let svc = Services {
            installer: Arc::new(NoInstaller),
            offer_tx: mpsc::unbounded_channel().0,
            int_tx: mpsc::unbounded_channel().0,
            research: Arc::new(std::sync::Mutex::new(None)),
        };
        handle_action(
            Action::Command(Command::Model(Some("new-model".into()))),
            &mut chat,
            &mut client,
            &mut events,
            &mut mode,
            &launcher,
            &store,
            &svc,
        )
        .await;
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert_eq!(chat.usage.model, None);
        assert!(render::status_line(&chat).contains("new-model"));
        assert_eq!(chat.usage_report().model.as_deref(), Some("new-model"));
        assert!(chat.transcript_markdown().contains("`new-model`"));
    }

    #[tokio::test]
    async fn failed_after_turn_send_restores_queue_and_clears_auto_turn() {
        // Path A: goal continuation with a queued message while disconnected.
        let mut chat = ChatState {
            session_id: Some("s1".into()),
            goal: Some(GoalState {
                text: "pass tests".into(),
                turns: 1,
            }),
            queued: vec!["follow up".into()],
            finished_turn: true,
            queue_due: true,
            ..Default::default()
        };
        chat.blocks
            .push(Block::Assistant("GOAL NOT MET: red".into()));
        send_after_turn(&mut chat, &None).await;
        assert_eq!(chat.input.text(), "follow up");
        assert!(chat.queued.is_empty());
        assert!(!chat.auto_turn);

        // Path A without a queued message still clears auto_turn.
        let mut chat = ChatState {
            session_id: Some("s1".into()),
            goal: Some(GoalState {
                text: "pass tests".into(),
                turns: 1,
            }),
            finished_turn: true,
            queue_due: true,
            ..Default::default()
        };
        chat.blocks
            .push(Block::Assistant("GOAL NOT MET: red".into()));
        send_after_turn(&mut chat, &None).await;
        assert!(!chat.auto_turn);

        // Path B: non-goal queued message while disconnected.
        let mut chat = ChatState {
            session_id: Some("s1".into()),
            queued: vec!["queued msg".into()],
            queue_due: true,
            ..Default::default()
        };
        send_after_turn(&mut chat, &None).await;
        assert_eq!(chat.input.text(), "queued msg");
        assert!(chat.queued.is_empty());
        assert!(!chat.auto_turn);
    }
}

#[cfg(test)]
mod resume_folder_tests {
    use super::session_folder_move;

    #[test]
    fn resume_moves_to_the_sessions_folder() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let folder = a.to_str().unwrap();
        assert_eq!(
            session_folder_move(folder, &b),
            Ok(Some(a.canonicalize().unwrap()))
        );
        assert_eq!(session_folder_move(folder, &a), Ok(None));
        assert_eq!(session_folder_move("", &b), Ok(None));
        let gone = t.path().join("gone");
        let e = session_folder_move(gone.to_str().unwrap(), &b).unwrap_err();
        assert!(e.contains("cannot be opened"), "{e}");
    }
}

#[cfg(test)]
mod lost_input_tests {
    use super::*;
    use crate::onboarding::secrets::MemorySecretStore;
    use crate::tui::state::Block;

    async fn act(
        action: Action,
        chat: &mut ChatState,
        client: &mut Option<Client>,
        events: &mut Option<EventRx>,
    ) -> Mode {
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        let mut mode = Mode::Chat;
        let svc = Services {
            installer: Arc::new(NoInstaller),
            offer_tx: mpsc::unbounded_channel().0,
            int_tx: mpsc::unbounded_channel().0,
            research: Arc::new(std::sync::Mutex::new(None)),
        };
        handle_action(
            action,
            chat,
            client,
            events,
            &mut mode,
            &crate::demo::DemoLauncher { speed: 0.0 },
            &MemorySecretStore::default(),
            &svc,
        )
        .await;
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        mode
    }

    fn noticed(chat: &ChatState, what: &str) -> bool {
        chat.blocks
            .iter()
            .any(|b| matches!(b, Block::Notice(t) if t.contains(what)))
    }

    #[tokio::test]
    async fn resuming_the_current_session_keeps_it() {
        let launcher = crate::demo::DemoLauncher { speed: 0.0 };
        let mut chat = ChatState::default();
        let (mut client, mut events) = (None, None);
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        connect(&launcher, &mut chat, &mut client, &mut events, None).await;
        let id = chat.session_id.clone().unwrap();
        let resume = Action::Command(Command::Resume(id.clone()));
        act(resume, &mut chat, &mut client, &mut events).await;
        assert!(noticed(&chat, "already in this session"));
        assert!(chat.discard.is_empty());
        assert_eq!(chat.empty_new_session, Some(id.clone()));

        // Reached by an id prefix, so only the core's answer names the session.
        let info = crate::client::ResumeInfo {
            session_id: id.clone(),
            message_count: 0,
            recent: vec![],
            session: None,
        };
        apply_resume(&mut chat, info);
        assert!(chat.discard.is_empty());
        assert_eq!(chat.empty_new_session, Some(id));
    }

    #[tokio::test]
    async fn provider_is_refused_while_a_turn_runs() {
        let mut chat = ChatState {
            busy: true,
            ..Default::default()
        };
        let provider = Action::Command(Command::Provider);
        let mode = act(provider, &mut chat, &mut None, &mut None).await;
        assert!(matches!(mode, Mode::Chat));
        assert!(noticed(&chat, "a turn is running"));
    }

    #[tokio::test]
    async fn a_message_that_cannot_be_sent_stays_in_the_input() {
        let mut chat = ChatState::default();
        let submit = Action::Submit("a long first message".into());
        act(submit, &mut chat, &mut None, &mut None).await;
        assert_eq!(chat.input.text(), "a long first message");
        assert_eq!(chat.history.entries(), ["a long first message"]);
    }

    #[tokio::test]
    async fn a_steered_mention_waits_to_be_attached() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("spec.md"), "x").unwrap();
        let mut chat = ChatState {
            busy: true,
            cwd: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let steer = Action::Steer("follow @spec.md".into());
        act(steer, &mut chat, &mut None, &mut None).await;
        assert_eq!(chat.queued, ["follow @spec.md"]);
        assert!(noticed(&chat, "sent with its attachment"));
    }

    #[tokio::test]
    async fn a_goal_typed_during_a_turn_goes_back_to_the_input() {
        let mut chat = ChatState {
            busy: true,
            ..Default::default()
        };
        let goal = Action::Command(Command::Goal(Some("all tests pass".into())));
        act(goal, &mut chat, &mut None, &mut None).await;
        assert_eq!(chat.input.text(), "/goal all tests pass");
        assert!(chat.goal.is_none());
    }
}

#[cfg(test)]
mod export_tests {
    use super::*;
    use crate::tui::state::Block;
    use serde_json::{json, Value};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn resumed_chat() -> ChatState {
        let mut chat = ChatState::default();
        let recent = pipishrimp_protocol::RecentMessage {
            role: "assistant".into(),
            text: "cut short…".into(),
        };
        let info = crate::client::ResumeInfo {
            session_id: "s1".into(),
            message_count: 4,
            recent: vec![recent],
            session: None,
        };
        apply_resume(&mut chat, info);
        chat.blocks.push(Block::User("a new question".into()));
        chat
    }

    #[tokio::test]
    async fn export_after_resume_has_the_whole_conversation_once() {
        let (t, server_end) = crate::client::DuplexTransport::pair();
        let (client, events) = Client::connect(Box::new(t));
        tokio::spawn(async move {
            let _keep = events;
            let (r, mut w) = tokio::io::split(server_end);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let call = json!({"id": "c1", "name": "read_file", "arguments": "{}"});
                let messages = json!([
                    {"role": "user", "content": "the first question"},
                    {"role": "assistant", "content": "", "toolCalls": [call]},
                    {"role": "tool", "content": "x", "toolCallId": "c1"},
                    {"role": "assistant", "content": "the whole answer"},
                    {"role": "user", "content": "a new question"},
                ]);
                let m = json!({"id": req["id"], "result": {"messages": messages}});
                w.write_all(format!("{m}\n").as_bytes()).await.unwrap();
            }
        });
        let (text, partial) = export_text(&mut resumed_chat(), Some(&client)).await;
        assert_eq!(partial, None);
        assert!(text.contains("the first question"), "{text}");
        assert!(text.contains("the whole answer"), "{text}");
        assert!(text.contains("(ok)"), "{text}");
        assert!(!text.contains("cut short"), "{text}");
        assert_eq!(text.matches("a new question").count(), 1, "{text}");
    }

    #[tokio::test]
    async fn export_without_the_history_says_it_is_partial() {
        let mut chat = resumed_chat();
        let (text, partial) = export_text(&mut chat, None).await;
        assert!(partial.is_some());
        assert!(text.contains("earlier messages omitted"), "{text}");
        assert!(text.contains("cut short"), "{text}");

        chat.reset_session("s2".into());
        assert_eq!(export_text(&mut chat, None).await.1, None);
    }
}

#[cfg(test)]
mod session_and_compact_tests {
    use super::*;
    use crate::onboarding::secrets::MemorySecretStore;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::{json, Value};
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    type Seen = Arc<std::sync::Mutex<Vec<Value>>>;

    /// A core that records every request and writes what `answer` returns for it.
    fn fake_core(
        mut answer: impl FnMut(&Value) -> Vec<(Value, Value)> + Send + 'static,
    ) -> (Client, EventRx, Seen) {
        let (t, server_end) = crate::client::DuplexTransport::pair();
        let (client, events) = Client::connect(Box::new(t));
        let seen = Seen::default();
        let log = seen.clone();
        tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(server_end);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                log.lock().unwrap().push(req.clone());
                for (id, result) in answer(&req) {
                    let m = json!({"id": id, "result": result});
                    w.write_all(format!("{m}\n").as_bytes()).await.unwrap();
                }
            }
        });
        (client, events, seen)
    }

    fn request(seen: &Seen, method: &str) -> Option<Value> {
        let log = seen.lock().unwrap();
        log.iter().find(|r| r["method"] == method).cloned()
    }

    fn compact_result(reason: &str) -> Value {
        json!({"compacted": false, "beforeTokens": 1, "afterTokens": 1,
               "summarizedMessages": 0, "reason": reason})
    }

    async fn act(
        action: Action,
        chat: &mut ChatState,
        client: &mut Option<Client>,
        int_tx: &mpsc::UnboundedSender<Internal>,
    ) {
        let svc = Services {
            installer: Arc::new(NoInstaller),
            offer_tx: mpsc::unbounded_channel().0,
            int_tx: int_tx.clone(),
            research: Arc::new(std::sync::Mutex::new(None)),
        };
        let (mut events, mut mode) = (None, Mode::Chat);
        let launcher = crate::demo::DemoLauncher { speed: 0.0 };
        let store = MemorySecretStore::default();
        let done = handle_action(
            action,
            chat,
            client,
            &mut events,
            &mut mode,
            &launcher,
            &store,
            &svc,
        );
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .expect("the event loop is blocked");
    }

    async fn finish_compaction(
        rx: &mut mpsc::UnboundedReceiver<Internal>,
        chat: &mut ChatState,
        client: &Option<Client>,
    ) {
        let got = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        let Ok(Some(Internal::Compacted(sid, r))) = got else {
            panic!("no compaction result");
        };
        compaction_done(chat, client, &sid, r).await;
    }

    fn chat() -> ChatState {
        ChatState {
            session_id: Some("s1".into()),
            model: Some("model-in-use".into()),
            turn_id: Some("earlier-turn".into()),
            empty_new_session: Some("s1".into()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn compact_can_be_stopped_and_keeps_the_typed_message() {
        let mut pending = Value::Null;
        let (client, _events, seen) = fake_core(move |req| match req["method"].as_str() {
            Some("session.compact") => {
                pending = req["id"].clone();
                vec![]
            }
            Some("turn.cancel") => vec![
                (req["id"].clone(), json!({"cancelled": true})),
                (pending.clone(), compact_result("cancelled")),
            ],
            _ => vec![],
        });
        let mut client = Some(client);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut chat = chat();
        let compact = Action::Command(Command::Compact(None));
        act(compact, &mut chat, &mut client, &tx).await;
        assert!(chat.busy && chat.compacting);
        assert_eq!(chat.empty_new_session.as_deref(), Some("s1"));

        let steer = Action::Steer("typed meanwhile".into());
        act(steer, &mut chat, &mut client, &tx).await;
        assert_eq!(chat.queued, ["typed meanwhile"]);

        let esc = chat.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(esc, Action::Cancel);
        act(esc, &mut chat, &mut client, &tx).await;
        finish_compaction(&mut rx, &mut chat, &client).await;

        assert!(!chat.busy && !chat.compacting);
        assert_eq!(chat.input.text(), "typed meanwhile");
        let cancel = request(&seen, "turn.cancel").unwrap();
        assert_eq!(cancel["params"]["turnId"], "", "{cancel}");
        let sent = request(&seen, "session.compact").unwrap();
        assert_eq!(sent["params"]["model"], "model-in-use");
        assert!(request(&seen, "turn.inject").is_none());
    }

    #[tokio::test]
    async fn a_message_typed_during_a_compaction_is_sent_after_it() {
        let (client, _events, seen) = fake_core(|req| match req["method"].as_str() {
            Some("session.compact") => vec![(req["id"].clone(), compact_result("too short"))],
            Some("turn.send") => vec![(req["id"].clone(), json!({"turnId": "t2"}))],
            _ => vec![],
        });
        let mut client = Some(client);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut chat = chat();
        let compact = Action::Command(Command::Compact(None));
        act(compact, &mut chat, &mut client, &tx).await;
        let steer = Action::Steer("typed meanwhile".into());
        act(steer, &mut chat, &mut client, &tx).await;
        finish_compaction(&mut rx, &mut chat, &client).await;

        let send = request(&seen, "turn.send").expect("queued message sent");
        assert_eq!(send["params"]["text"], "typed meanwhile");
        assert!(chat.queued.is_empty() && chat.busy && !chat.compacting);
    }

    #[tokio::test]
    async fn esc_before_the_first_event_names_the_new_turn() {
        let (client, _events, seen) = fake_core(|req| match req["method"].as_str() {
            Some("turn.send") => vec![(req["id"].clone(), json!({"turnId": "t2"}))],
            _ => vec![(req["id"].clone(), json!({"cancelled": true}))],
        });
        let mut client = Some(client);
        let (tx, _rx) = mpsc::unbounded_channel();
        let mut chat = chat();
        let send = Action::Submit("second message".into());
        act(send, &mut chat, &mut client, &tx).await;
        let esc = chat.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(esc, Action::Cancel);
        act(esc, &mut chat, &mut client, &tx).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while request(&seen, "turn.cancel").is_none() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("no turn.cancel");
        let cancel = request(&seen, "turn.cancel").unwrap();
        assert_eq!(cancel["params"]["turnId"], "t2", "{cancel}");
    }

    #[test]
    fn export_and_diff_expand_the_home_folder() {
        use std::path::Path;
        let (dir, home) = (Path::new("/work"), Path::new("/home/u"));
        let at = |a: &str| export_path(Some(a.into()), None, dir, Some(home)).unwrap();
        assert_eq!(at("~/Desktop/chat.md"), home.join("Desktop/chat.md"));
        assert_eq!(at("My notes.md"), dir.join("My notes.md"));
        assert_eq!(
            export_path(None, Some("4fa83d2a-0000"), dir, None).unwrap(),
            dir.join("pipishrimp-4fa83d2a.md")
        );
        assert_eq!(
            diff_target(Some("~/a b".into()), dir, Some(home)).unwrap(),
            Some(home.join("a b").to_string_lossy().into_owned())
        );
        assert_eq!(
            diff_target(Some("all".into()), dir, Some(home)).unwrap(),
            Some("all".into())
        );
    }

    #[tokio::test]
    async fn discarded_sessions_are_only_deleted_when_empty() {
        let (client, _events, seen) =
            fake_core(|req| vec![(req["id"].clone(), json!({"deleted": false}))]);
        let mut chat = ChatState {
            discard: vec!["x".into()],
            ..Default::default()
        };
        flush_discards(&client, &mut chat).await;
        let delete = request(&seen, "session.delete").unwrap();
        assert_eq!(delete["params"]["onlyIfEmpty"], true);
    }

    #[tokio::test]
    async fn continue_latest_skips_sessions_nobody_wrote_to() {
        let folder = std::env::current_dir().unwrap();
        let (client, _events, seen) = fake_core(move |req| {
            let result = match req["method"].as_str() {
                Some("session.list") => json!({"sessions": [
                    {"sessionId": "empty", "title": "CLI session", "createdAt": 9,
                     "updatedAt": 9, "projectFolder": folder},
                    {"sessionId": "used", "title": "fix it", "createdAt": 1,
                     "updatedAt": 2, "projectFolder": folder},
                ]}),
                _ => json!({"sessionId": "used", "messageCount": 2}),
            };
            vec![(req["id"].clone(), result)]
        });
        let mut chat = ChatState::default();
        continue_latest(&client, &mut chat).await;
        let resume = request(&seen, "session.resume").unwrap();
        assert_eq!(resume["params"]["sessionId"], "used");
    }
}

#[cfg(test)]
mod saved_settings_tests {
    use super::*;
    use crate::onboarding::secrets::{account_for, MemorySecretStore};

    fn temp_config() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = Some(dir.path().to_path_buf()));
        dir
    }

    fn openai_config(orchestrator: config::OrchestratorSettings) -> config::Config {
        config::Config {
            provider: Some("openai".into()),
            model: Some("m".into()),
            orchestrator: Some(orchestrator),
            ..Default::default()
        }
    }

    fn openai_store() -> MemorySecretStore {
        let store = MemorySecretStore::default();
        store.set(&account_for("openai"), "sk-test").unwrap();
        store
    }

    fn stale_chat() -> ChatState {
        let mut chat = ChatState::default();
        chat.agents.cfg.enabled = true;
        chat.agents.cfg.default_worker_model = Some("old-provider-worker".into());
        chat
    }

    fn services() -> Services {
        Services {
            installer: Arc::new(NoInstaller),
            offer_tx: mpsc::unbounded_channel().0,
            int_tx: mpsc::unbounded_channel().0,
            research: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    async fn command(chat: &mut ChatState, store: &dyn SecretStore, cmd: Command) {
        let (mut client, mut events) = (None, None);
        let mut mode = Mode::Chat;
        let launcher = crate::demo::DemoLauncher { speed: 0.0 };
        handle_action(
            Action::Command(cmd),
            chat,
            &mut client,
            &mut events,
            &mut mode,
            &launcher,
            store,
            &services(),
        )
        .await;
    }

    #[tokio::test]
    async fn a_new_provider_replaces_the_worker_model_in_memory_too() {
        let _dir = temp_config();
        config::save(&openai_config(config::OrchestratorSettings {
            enabled: true,
            ..Default::default()
        }))
        .unwrap();
        let mut chat = stale_chat();
        let (mut client, mut events) = (None, None);
        let launcher = crate::demo::DemoLauncher { speed: 0.0 };
        let store = openai_store();
        finish_onboarding(&launcher, &mut chat, &mut client, &mut events, &store).await;
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert!(chat.agents.enabled());
        assert_eq!(chat.agents.cfg.default_worker_model, None);
    }

    #[tokio::test]
    async fn a_broken_config_is_named_and_retry_reads_the_repaired_one() {
        let dir = temp_config();
        std::fs::write(dir.path().join("config.toml"), "provider = [broken\n").unwrap();
        let store = openai_store();
        assert!(matches!(
            try_resolve(&store),
            Err(ResolveError::Invalid(m)) if m.contains("cannot read") && m.contains("config.toml")
        ));
        // The user replaces the file: saving never writes over one that cannot be read.
        std::fs::remove_file(dir.path().join("config.toml")).unwrap();
        config::save(&openai_config(config::OrchestratorSettings {
            enabled: true,
            default_worker_model: Some("repaired-worker".into()),
            ..Default::default()
        }))
        .unwrap();
        let mut chat = ChatState::default();
        command(&mut chat, &store, Command::Retry).await;
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert_eq!(
            chat.agents.cfg.default_worker_model.as_deref(),
            Some("repaired-worker")
        );
    }

    #[tokio::test]
    async fn model_says_when_the_main_agent_does_not_follow() {
        let _dir = temp_config();
        let mut chat = ChatState {
            session_id: Some("s1".into()),
            model: Some("old-model".into()),
            price: Some((1.0, 2.0)),
            ..Default::default()
        };
        chat.agents.cfg.enabled = true;
        chat.agents.cfg.orchestrator_model = Some("pinned-main".into());
        let store = MemorySecretStore::default();
        command(&mut chat, &store, Command::Model(Some("new-model".into()))).await;
        assert_eq!(chat.model.as_deref(), Some("new-model"));
        assert_eq!(chat.price, Some((1.0, 2.0)));
        let said = format!("{:?}", chat.blocks);
        assert!(
            said.contains("still uses pinned-main") && said.contains("/orchestrate main none"),
            "{said}"
        );
        // Unpinned, the session model is what runs, and what is priced.
        let unpinned = config::OrchestratorSettings {
            enabled: true,
            ..Default::default()
        };
        sync_orchestrator(&mut chat, None, &unpinned).await;
        config::TEST_CONFIG_DIR.with(|c| *c.borrow_mut() = None);
        assert_eq!(chat.price, price_of("new-model"));
    }

    #[test]
    fn skipped_command_files_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        let commands = dir.path().join("cfg/commands");
        std::fs::create_dir_all(&commands).unwrap();
        std::fs::write(commands.join("Review.md"), "review").unwrap();
        let mut options = pipishrimp_plugins::LoadOptions::new("0.0.6", vec![]);
        options.paths = Some(pipishrimp_plugins::Paths {
            config_dir: dir.path().join("cfg"),
            data_dir: dir.path().join("data"),
        });
        options.workdir = Some(dir.path().to_path_buf());
        let mut context = session::ContextLoader::default();
        context.set_plugin_options(options);
        let lines = context_notices(&context);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("plugin: ") && l.contains("Review.md")),
            "{lines:?}"
        );
    }
}
