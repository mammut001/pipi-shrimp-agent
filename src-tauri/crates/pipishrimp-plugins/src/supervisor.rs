//! Plugin process supervisor (phase 3), reusable by the tool-provider phase.
//!
//! One [`Supervisor`] manages one plugin process (an MCP server or a tool provider):
//!
//! * **Never a shell**: the executable is exec'd directly with an argument vector. (On Windows
//!   a `.cmd` launcher such as `npx.cmd` runs through `cmd.exe`, the only way to start one; the
//!   standard library escapes the arguments.)
//! * **Scrubbed environment**: the child starts from an *empty* environment and gets only
//!   `PATH HOME LANG LC_ALL TERM TMPDIR` (plus [`WINDOWS_BASE_ENV`] on Windows), the manifest's
//!   `env` table and the parent variables the manifest lists in `permissions.env` (see
//!   [`scrubbed_env`]).
//! * **Own process group** (unix): stop, drop and [`shutdown_all`] kill the whole group, so
//!   grandchildren never outlive the server (same technique as the acceptance-command runner).
//!   On Windows the process gets a hidden console of its own (no window, no Ctrl+C from the
//!   CLI's terminal) and stop / drop / [`shutdown_all`] end its whole tree with `taskkill /T`.
//! * **Lazy**: nothing starts until the first [`Supervisor::acquire`].
//! * **Logs**: stderr is appended to `<data dir>/plugins/<plugin>/logs/<name>.log`, rotated at
//!   1 MiB keeping 2 old files.
//! * **Restart policy**: a dead process is restarted on the next `acquire`, at most
//!   `max_restarts` (3) times within `window` (5 min); after that the server is `failed`
//!   with the last error and stays failed until [`Supervisor::reset`] (or a new CLI run).
//!
//! The protocol on the pipes (MCP JSON-RPC lines, a provider protocol, ...) is the caller's:
//! `acquire` hands out a [`ProcessGuard`] that serialises exchanges and gives access to the
//! piped stdin/stdout.

use std::collections::{BTreeMap, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};

use crate::mcp::is_secret_name;
use crate::state::Paths;

/// Parent variables every plugin process receives (when set).
pub const BASE_ENV: &[&str] = &["PATH", "HOME", "LANG", "LC_ALL", "TERM", "TMPDIR"];
/// And on Windows these: Node.js cannot open a socket without `SYSTEMROOT`, npm keeps its cache
/// under the profile folders, and Playwright looks for Chrome under the program folders.
pub const WINDOWS_BASE_ENV: &[&str] = &[
    "SYSTEMROOT",
    "SYSTEMDRIVE",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "PROGRAMW6432",
];
/// `CREATE_NO_WINDOW`: a console process with a hidden console of its own.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const LOG_MAX_BYTES: u64 = 1024 * 1024;
/// Rotated files kept next to the live log (`name.log.1`, `name.log.2`).
pub const LOG_KEEP: usize = 2;
/// Longest line read from a plugin's stdout.
pub const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// One line from [`PluginProcess::recv_line_or_skip`].
#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Text(String),
    /// Longer than the limit: discarded up to its newline, keeping both ends (enough to tell
    /// which request it answers).
    TooLong {
        head: String,
        tail: String,
    },
}

/// Bytes kept from each end of a discarded line.
const SKIPPED_KEEP: usize = 4096;

struct Skipped {
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl Skipped {
    fn new(seen: Vec<u8>) -> Self {
        Self {
            head: seen[..seen.len().min(SKIPPED_KEEP)].to_vec(),
            tail: seen[seen.len().saturating_sub(SKIPPED_KEEP)..].to_vec(),
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let room = SKIPPED_KEEP.saturating_sub(self.head.len());
        self.head.extend_from_slice(&chunk[..chunk.len().min(room)]);
        self.tail
            .extend_from_slice(&chunk[chunk.len().saturating_sub(SKIPPED_KEEP)..]);
        let extra = self.tail.len().saturating_sub(SKIPPED_KEEP);
        self.tail.drain(..extra);
    }

    fn finish(self) -> Line {
        Line::TooLong {
            head: String::from_utf8_lossy(&self.head).into_owned(),
            tail: String::from_utf8_lossy(&self.tail)
                .trim_end_matches('\r')
                .to_string(),
        }
    }
}

/// `<data dir>/plugins/<plugin>/logs/<name>.log`
pub fn log_path(paths: &Paths, plugin: &str, name: &str) -> PathBuf {
    paths
        .plugin_dir(plugin)
        .join("logs")
        .join(format!("{name}.log"))
}

/// `<data dir>/plugins/<plugin>/data`: the `{data_dir}` placeholder. Kept across updates,
/// removed with the plugin.
pub fn data_dir(paths: &Paths, plugin: &str) -> PathBuf {
    paths.plugin_dir(plugin).join("data")
}

/// Everything needed to start one plugin process.
#[derive(Debug, Clone)]
pub struct PluginProcessSpec {
    pub plugin: String,
    pub name: String,
    /// Absolute path of the executable (already resolved; never looked up through a shell).
    pub command: PathBuf,
    pub args: Vec<String>,
    /// The manifest's `env` table, placeholders already expanded.
    pub env: BTreeMap<String, String>,
    /// Parent variables to pass through (the manifest's `permissions.env`).
    pub pass_env: Vec<String>,
    /// The session work dir.
    pub cwd: PathBuf,
    /// Default per-call timeout for protocol users.
    pub timeout: Duration,
    pub log_path: PathBuf,
}

#[derive(Debug, Clone, Copy)]
pub struct RestartPolicy {
    pub max_restarts: u32,
    pub window: Duration,
    /// How long `stop` waits for the process to exit after closing its stdin.
    pub stop_grace: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            max_restarts: 3,
            window: Duration::from_secs(300),
            stop_grace: Duration::from_millis(1500),
        }
    }
}

/// The limit in [`RestartPolicy::default`], in the words `plugin info` and a mid-call error both use.
pub const RESTART_POLICY: &str =
    "at most 3 times in 5 minutes, then it stays failed until pipishrimp (or the desktop app) is restarted or the installed plugins change";

/// Sentence after a tool call whose server stopped. A crash is restarted on the next call until
/// the budget is spent; `record_crash` then marks the server failed and the next call does not
/// start it. `will_restart` is that next-call fact, not a promise that every crash comes back.
pub fn restart_followup(will_restart: bool) -> String {
    if will_restart {
        format!("It will be restarted on the next call, {RESTART_POLICY}.")
    } else {
        "It will not be restarted until pipishrimp (or the desktop app) is restarted or the installed plugins change (it stopped too many times in 5 minutes)."
            .to_string()
    }
}

pub type EnvSource = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;
/// Runs before every (re)start; an error marks the server failed (used to re-verify the
/// package checksum so a tampered plugin never starts).
pub type PreSpawn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

#[derive(Clone, Default)]
pub struct SupervisorOptions {
    pub policy: RestartPolicy,
    /// Source of parent variables; defaults to the process environment.
    pub env_source: Option<EnvSource>,
    pub pre_spawn: Option<PreSpawn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    NotStarted,
    Running,
    Failed,
}

impl std::fmt::Display for ProcessState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotStarted => "not started",
            Self::Running => "running",
            Self::Failed => "failed",
        })
    }
}

#[derive(Debug, Clone)]
pub struct ProcessStatus {
    pub plugin: String,
    pub name: String,
    pub state: ProcessState,
    pub last_error: Option<String>,
    /// Starts after the first one, within the policy window.
    pub restarts: u32,
    pub log_path: PathBuf,
    pub pid: Option<u32>,
}

/// Why `acquire` produced no process.
#[derive(Debug, Clone)]
pub struct SupervisorError {
    /// What the process is called in messages (`MCP server`, `tool provider`).
    pub kind: &'static str,
    pub plugin: String,
    pub name: String,
    pub message: String,
    pub log_path: PathBuf,
}

impl std::fmt::Display for SupervisorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} '{}/{}' is not available: {} (log: {})",
            self.kind,
            self.plugin,
            self.name,
            self.message,
            self.log_path.display()
        )
    }
}
impl std::error::Error for SupervisorError {}

// ------------------------------------------------------------ environment

/// The environment a plugin process gets. Starts empty; see the module docs.
/// `parent` looks up a variable of the CLI's own environment.
pub fn scrubbed_env(
    spec: &PluginProcessSpec,
    parent: &dyn Fn(&str) -> Option<String>,
) -> BTreeMap<String, String> {
    scrubbed_env_for(spec, parent, cfg!(windows))
}

fn scrubbed_env_for(
    spec: &PluginProcessSpec,
    parent: &dyn Fn(&str) -> Option<String>,
    windows: bool,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let windows_base: &[&str] = if windows { WINDOWS_BASE_ENV } else { &[] };
    for k in BASE_ENV.iter().chain(windows_base) {
        if is_secret_name(k) {
            continue;
        }
        if let Some(v) = parent(k) {
            env.insert((*k).to_string(), v);
        }
    }
    // Bytecode Python writes next to a packaged module would fail the next checksum.
    env.insert("PYTHONDONTWRITEBYTECODE".to_string(), "1".to_string());
    // Explicit opt-in through the manifest's `permissions.env`.
    for k in &spec.pass_env {
        let ok = !k.is_empty()
            && k.len() <= 64
            && k.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
            && !k.as_bytes()[0].is_ascii_digit();
        if !ok {
            continue;
        }
        if let Some(v) = parent(k) {
            env.insert(k.clone(), v);
        }
    }
    for (k, v) in &spec.env {
        env.insert(k.clone(), v.clone());
    }
    env
}

/// Credential-like `permissions.env` names with no value from `plugin env`, the manifest or the
/// parent. Other unset names are usually optional settings.
pub fn missing_secrets(
    spec: &PluginProcessSpec,
    parent: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    spec.pass_env
        .iter()
        .filter(|k| is_secret_name(k) && !spec.env.contains_key(*k) && parent(k).is_none())
        .cloned()
        .collect()
}

fn missing_secrets_text(plugin: &str, names: &[String]) -> String {
    format!(
        "{} not set in pipishrimp's environment (the desktop app does not read your shell profile); store it with `pipishrimp plugin env {plugin} {}=...`",
        names.join(", "),
        names[0]
    )
}

// ------------------------------------------------------------ log rotation

/// Append-only log file that rotates by size.
pub struct RotatingLog {
    path: PathBuf,
    max_bytes: u64,
    keep: usize,
    file: Option<std::fs::File>,
    size: u64,
}

impl RotatingLog {
    pub fn open(path: &Path, max_bytes: u64, keep: usize) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        let size = file.metadata()?.len();
        Ok(Self {
            path: path.to_path_buf(),
            max_bytes,
            keep,
            file: Some(file),
            size,
        })
    }

    fn numbered(&self, n: usize) -> PathBuf {
        let mut s = self.path.clone().into_os_string();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        self.file = None;
        if self.keep == 0 {
            std::fs::remove_file(&self.path)?;
        } else {
            for i in (1..self.keep).rev() {
                let from = self.numbered(i);
                if from.exists() {
                    std::fs::rename(&from, self.numbered(i + 1))?;
                }
            }
            std::fs::rename(&self.path, self.numbered(1))?;
        }
        self.file = Some(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?,
        );
        self.size = 0;
        Ok(())
    }

    pub fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        if self.size > 0 && self.size + data.len() as u64 > self.max_bytes {
            self.rotate()?;
        }
        if let Some(f) = self.file.as_mut() {
            f.write_all(data)?;
            self.size += data.len() as u64;
        }
        Ok(())
    }
}

// ------------------------------------------------------------ live processes

static LIVE_GROUPS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static SUPERVISORS: Mutex<Vec<Weak<Supervisor>>> = Mutex::new(Vec::new());

#[cfg(unix)]
fn kill_group(pid: u32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: plain kill(2) on the process group created at spawn (pgid == pid).
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}
/// The process and everything it started (`npx.cmd` -> cmd.exe -> Node.js -> the browser).
/// Called while our handle on the child is open, so its pid cannot have been reused.
#[cfg(windows)]
fn kill_group(pid: u32) {
    use std::os::windows::process::CommandExt as _;
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}
#[cfg(not(any(unix, windows)))]
fn kill_group(_pid: u32) {}

fn forget_group(pid: u32) {
    LIVE_GROUPS.lock().unwrap().retain(|p| *p != pid);
}

/// Kill every plugin process group started by this process. Called by the CLI right before
/// it exits (`process::exit` skips destructors).
pub fn shutdown_all() {
    let pids: Vec<u32> = std::mem::take(&mut *LIVE_GROUPS.lock().unwrap());
    for p in pids {
        kill_group(p);
    }
}

/// Status of every supervisor of this process (empty in a fresh `plugin info` run).
pub fn snapshot() -> Vec<ProcessStatus> {
    let mut v = SUPERVISORS.lock().unwrap();
    v.retain(|w| w.strong_count() > 0);
    v.iter()
        .filter_map(Weak::upgrade)
        .map(|s| s.status())
        .collect()
}

// ------------------------------------------------------------ the process

/// A running plugin process with piped stdin/stdout. Dropping it kills the process group.
pub struct PluginProcess {
    child: Child,
    pid: Option<u32>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    partial: Vec<u8>,
    /// An oversized line being discarded; like `partial`, kept across cancelled reads.
    skipped: Option<Skipped>,
    stderr_task: Option<tokio::task::JoinHandle<()>>,
    tail: Arc<Mutex<VecDeque<String>>>,
}

impl PluginProcess {
    /// Start the process. Must run inside a tokio runtime.
    pub fn spawn(
        spec: &PluginProcessSpec,
        parent_env: &dyn Fn(&str) -> Option<String>,
    ) -> std::io::Result<Self> {
        let env = scrubbed_env(spec, parent_env);
        let missing = missing_secrets(spec, parent_env);
        let mut cmd = Command::new(&spec.command);
        cmd.args(&spec.args)
            .env_clear()
            .envs(&env)
            .current_dir(&spec.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Own process group, so everything the server starts dies with it.
        #[cfg(unix)]
        cmd.process_group(0);
        // Windows: no console window (the desktop app has none to lend) and no Ctrl+C from the
        // terminal the CLI runs in.
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn()?;
        let pid = child.id();
        if let Some(p) = pid {
            LIVE_GROUPS.lock().unwrap().push(p);
        }
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().expect("piped"));
        let tail = Arc::new(Mutex::new(VecDeque::new()));
        let stderr_task = child.stderr.take().map(|e| {
            let mut log = RotatingLog::open(&spec.log_path, LOG_MAX_BYTES, LOG_KEEP).ok();
            if let Some(l) = log.as_mut() {
                let secs = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let _ = l.write(
                    format!(
                        "--- {}/{} started (unix time {secs}) ---\n",
                        spec.plugin, spec.name
                    )
                    .as_bytes(),
                );
                if !missing.is_empty() {
                    let text = missing_secrets_text(&spec.plugin, &missing);
                    let _ = l.write(format!("--- {text} ---\n").as_bytes());
                }
            }
            tokio::spawn(pump_stderr(e, log, tail.clone()))
        });
        Ok(Self {
            child,
            pid,
            stdin,
            stdout,
            partial: Vec::new(),
            skipped: None,
            stderr_task,
            tail,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Write one line (`\n` appended) and flush. Not cancel-safe: bound it with a timeout
    /// instead of racing it against cancellation.
    pub async fn send_line(&mut self, line: &str) -> std::io::Result<()> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "stdin closed"))?;
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await
    }

    /// Read one line from stdout (without the newline). `Ok(None)` is EOF. Cancel-safe:
    /// partial data is kept for the next call. A line longer than `max` bytes is an error.
    pub async fn recv_line(&mut self, max: usize) -> std::io::Result<Option<String>> {
        let Self {
            stdout, partial, ..
        } = self;
        loop {
            let avail = stdout.fill_buf().await?;
            if avail.is_empty() {
                if partial.is_empty() {
                    return Ok(None);
                }
                let line = String::from_utf8_lossy(partial).into_owned();
                partial.clear();
                return Ok(Some(line));
            }
            match avail.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    partial.extend_from_slice(&avail[..i]);
                    stdout.consume(i + 1);
                    let line = String::from_utf8_lossy(partial)
                        .trim_end_matches('\r')
                        .to_string();
                    partial.clear();
                    return Ok(Some(line));
                }
                None => {
                    let n = avail.len();
                    partial.extend_from_slice(avail);
                    stdout.consume(n);
                    if partial.len() > max {
                        partial.clear();
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("line longer than {max} bytes"),
                        ));
                    }
                }
            }
        }
    }

    /// Like [`recv_line`](Self::recv_line), but a line longer than `max` bytes is discarded
    /// through its newline and reported as [`Line::TooLong`], so the stream stays usable.
    /// Cancel-safe.
    pub async fn recv_line_or_skip(&mut self, max: usize) -> std::io::Result<Option<Line>> {
        let Self {
            stdout,
            partial,
            skipped,
            ..
        } = self;
        loop {
            // The only await: everything taken from the buffer is stored before the next one.
            let avail = stdout.fill_buf().await?;
            let eof = avail.is_empty();
            let newline = avail.iter().position(|b| *b == b'\n');
            let chunk = &avail[..newline.unwrap_or(avail.len())];
            if let Some(s) = skipped.as_mut() {
                s.push(chunk);
            } else {
                partial.extend_from_slice(chunk);
                if partial.len() > max {
                    *skipped = Some(Skipped::new(std::mem::take(partial)));
                }
            }
            let used = chunk.len() + usize::from(newline.is_some());
            stdout.consume(used);
            if newline.is_none() && !eof {
                continue;
            }
            if let Some(s) = skipped.take() {
                return Ok(Some(s.finish()));
            }
            if eof && partial.is_empty() {
                return Ok(None);
            }
            let line = String::from_utf8_lossy(partial)
                .trim_end_matches('\r')
                .to_string();
            partial.clear();
            return Ok(Some(Line::Text(line)));
        }
    }

    /// `Some(status)` once the main process has exited.
    pub fn try_exit(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Last lines the process wrote to stderr, formatted for an error message.
    pub fn stderr_tail(&self) -> String {
        let t = self.tail.lock().unwrap();
        if t.is_empty() {
            return String::new();
        }
        let start = t.len().saturating_sub(5);
        format!(
            "; stderr: {}",
            t.iter()
                .skip(start)
                .cloned()
                .collect::<Vec<_>>()
                .join(" | ")
        )
    }

    fn kill_now(&mut self) {
        if let Some(pid) = self.pid.take() {
            kill_group(pid);
            forget_group(pid);
        }
        let _ = self.child.start_kill();
    }

    /// Close stdin, wait up to `grace` for a clean exit, then kill the whole group.
    pub async fn stop(&mut self, grace: Duration) {
        drop(self.stdin.take());
        let _ = tokio::time::timeout(grace, self.child.wait()).await;
        self.kill_now();
        let _ = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await;
        if let Some(t) = self.stderr_task.take() {
            let _ = tokio::time::timeout(Duration::from_millis(200), t).await;
        }
    }
}

impl Drop for PluginProcess {
    fn drop(&mut self) {
        self.kill_now();
        if let Some(t) = self.stderr_task.take() {
            t.abort();
        }
    }
}

async fn pump_stderr(
    mut r: ChildStderr,
    mut log: Option<RotatingLog>,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let mut buf = [0u8; 4096];
    let mut line: Vec<u8> = Vec::new();
    let push = |line: &mut Vec<u8>| {
        if line.is_empty() {
            return;
        }
        let mut t = tail.lock().unwrap();
        if t.len() >= 20 {
            t.pop_front();
        }
        t.push_back(String::from_utf8_lossy(line).trim().to_string());
        line.clear();
    };
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Some(l) = log.as_mut() {
                    if l.write(&buf[..n]).is_err() {
                        log = None;
                    }
                }
                for b in &buf[..n] {
                    if *b == b'\n' {
                        push(&mut line);
                    } else if line.len() < 300 {
                        line.push(*b);
                    }
                }
            }
        }
    }
    push(&mut line);
}

// ------------------------------------------------------------ supervisor

struct Inner {
    proc: Option<PluginProcess>,
    /// Start times inside the restart window.
    starts: VecDeque<Instant>,
    generation: u64,
}

struct StatusInner {
    state: ProcessState,
    last_error: Option<String>,
    pid: Option<u32>,
    restarts: u32,
    failure_notice_pending: bool,
    env_notice: Option<String>,
    env_warned: bool,
}

pub struct Supervisor {
    kind: &'static str,
    spec: PluginProcessSpec,
    opts: SupervisorOptions,
    inner: tokio::sync::Mutex<Inner>,
    status: Mutex<StatusInner>,
}

/// Exclusive use of the (live) process for one request/response exchange.
pub struct ProcessGuard<'a> {
    sup: &'a Supervisor,
    inner: tokio::sync::MutexGuard<'a, Inner>,
    /// True when this `acquire` just started the process: run the protocol handshake.
    pub fresh: bool,
    /// Increases with every (re)start; lets callers invalidate caches on reconnect.
    pub generation: u64,
}

impl Supervisor {
    /// Nothing is started here.
    pub fn new(spec: PluginProcessSpec, opts: SupervisorOptions) -> Arc<Supervisor> {
        Self::new_with_kind(spec, opts, "MCP server")
    }

    /// Like [`new`](Self::new); `kind` names the process in error and notice texts.
    pub fn new_with_kind(
        spec: PluginProcessSpec,
        opts: SupervisorOptions,
        kind: &'static str,
    ) -> Arc<Supervisor> {
        let sup = Arc::new(Supervisor {
            kind,
            spec,
            opts,
            inner: tokio::sync::Mutex::new(Inner {
                proc: None,
                starts: VecDeque::new(),
                generation: 0,
            }),
            status: Mutex::new(StatusInner {
                state: ProcessState::NotStarted,
                last_error: None,
                pid: None,
                restarts: 0,
                failure_notice_pending: false,
                env_notice: None,
                env_warned: false,
            }),
        });
        SUPERVISORS.lock().unwrap().push(Arc::downgrade(&sup));
        sup
    }

    pub fn spec(&self) -> &PluginProcessSpec {
        &self.spec
    }

    pub fn status(&self) -> ProcessStatus {
        let s = self.status.lock().unwrap();
        ProcessStatus {
            plugin: self.spec.plugin.clone(),
            name: self.spec.name.clone(),
            state: s.state,
            last_error: s.last_error.clone(),
            restarts: s.restarts,
            log_path: self.spec.log_path.clone(),
            pid: s.pid,
        }
    }

    /// `Some(text)` exactly once after the server became `failed`.
    pub fn take_failure_notice(&self) -> Option<String> {
        let mut s = self.status.lock().unwrap();
        if s.state == ProcessState::Failed && s.failure_notice_pending {
            s.failure_notice_pending = false;
            return Some(format!(
                "{} '{}/{}' failed and will not be restarted until pipishrimp (or the desktop app) is restarted or the installed plugins change: {} (log: {})",
                self.kind,
                self.spec.plugin,
                self.spec.name,
                s.last_error.clone().unwrap_or_default(),
                self.spec.log_path.display()
            ));
        }
        None
    }

    /// `Some(text)` once, after the first start without a credential it was meant to get.
    pub fn take_env_notice(&self) -> Option<String> {
        self.status.lock().unwrap().env_notice.take()
    }

    fn err(&self, message: String) -> SupervisorError {
        SupervisorError {
            kind: self.kind,
            plugin: self.spec.plugin.clone(),
            name: self.spec.name.clone(),
            message,
            log_path: self.spec.log_path.clone(),
        }
    }

    fn check_failed(&self) -> Result<(), SupervisorError> {
        let s = self.status.lock().unwrap();
        if s.state == ProcessState::Failed {
            return Err(self.err(format!(
                "it failed earlier and is not restarted until pipishrimp (or the desktop app) is restarted or the installed plugins change ({})",
                s.last_error.clone().unwrap_or_default()
            )));
        }
        Ok(())
    }

    fn set_failed(&self, error: String) {
        let mut s = self.status.lock().unwrap();
        s.state = ProcessState::Failed;
        s.last_error = Some(error);
        s.pid = None;
        s.failure_notice_pending = true;
    }

    fn prune(&self, inner: &mut Inner) {
        let now = Instant::now();
        while inner
            .starts
            .front()
            .is_some_and(|t| now.duration_since(*t) > self.opts.policy.window)
        {
            inner.starts.pop_front();
        }
    }

    /// The process died (or was killed): remember why, and fail the server when the
    /// restart budget is spent.
    fn record_crash(&self, inner: &mut Inner, message: String) {
        self.prune(inner);
        let spent = inner.starts.len() > self.opts.policy.max_restarts as usize;
        let mut s = self.status.lock().unwrap();
        s.last_error = Some(message.clone());
        s.pid = None;
        if s.state != ProcessState::Failed {
            s.state = ProcessState::NotStarted;
        }
        drop(s);
        if spent {
            self.set_failed(format!(
                "stopped {} times within {} s; last error: {message}",
                inner.starts.len(),
                self.opts.policy.window.as_secs()
            ));
        }
    }

    /// Get the live process, starting it first when needed (lazy start, restart policy).
    pub async fn acquire(&self) -> Result<ProcessGuard<'_>, SupervisorError> {
        let mut inner = self.inner.lock().await;
        self.check_failed()?;
        if let Some(p) = inner.proc.as_mut() {
            if let Some(st) = p.try_exit() {
                let msg = format!("the server exited unexpectedly ({st}){}", p.stderr_tail());
                inner.proc = None;
                self.record_crash(&mut inner, msg);
                self.check_failed()?;
            }
        }
        let fresh = inner.proc.is_none();
        if fresh {
            self.prune(&mut inner);
            if let Some(pre) = &self.opts.pre_spawn {
                if let Err(e) = pre() {
                    self.set_failed(format!("not started: {e}"));
                    return Err(self.err(format!("not started: {e}")));
                }
            }
            let parent: EnvSource = self
                .opts
                .env_source
                .clone()
                .unwrap_or_else(|| Arc::new(|k: &str| std::env::var(k).ok()));
            match PluginProcess::spawn(&self.spec, &*parent) {
                Ok(p) => {
                    let mut s = self.status.lock().unwrap();
                    s.state = ProcessState::Running;
                    s.pid = p.pid();
                    s.restarts = inner.starts.len() as u32;
                    let missing = missing_secrets(&self.spec, &*parent);
                    if !missing.is_empty() && !s.env_warned {
                        s.env_warned = true;
                        s.env_notice = Some(format!(
                            "{} '{}/{}' started without a credential: {}",
                            self.kind,
                            self.spec.plugin,
                            self.spec.name,
                            missing_secrets_text(&self.spec.plugin, &missing)
                        ));
                    }
                    drop(s);
                    inner.proc = Some(p);
                    inner.starts.push_back(Instant::now());
                    inner.generation += 1;
                }
                Err(e) => {
                    let msg = format!("cannot start {}: {e}", self.spec.command.display());
                    self.set_failed(msg.clone());
                    return Err(self.err(msg));
                }
            }
        }
        let generation = inner.generation;
        Ok(ProcessGuard {
            sup: self,
            inner,
            fresh,
            generation,
        })
    }

    /// Stop the process (graceful, then group kill). The server may start again on the
    /// next `acquire`.
    pub async fn stop(&self) {
        let mut inner = self.inner.lock().await;
        if let Some(mut p) = inner.proc.take() {
            // A clean stop should not spend the crash restart budget.
            if p.try_exit().is_none() {
                inner.starts.pop_back();
            }
            p.stop(self.opts.policy.stop_grace).await;
        }
        let mut s = self.status.lock().unwrap();
        if s.state == ProcessState::Running {
            s.state = ProcessState::NotStarted;
        }
        s.pid = None;
    }

    /// Clear the failed state and the restart history (`plugin enable`).
    pub async fn reset(&self) {
        let mut inner = self.inner.lock().await;
        inner.starts.clear();
        let mut s = self.status.lock().unwrap();
        s.state = if inner.proc.is_some() {
            ProcessState::Running
        } else {
            ProcessState::NotStarted
        };
        s.last_error = None;
        s.restarts = 0;
        s.failure_notice_pending = false;
    }
}

impl ProcessGuard<'_> {
    pub fn process(&mut self) -> &mut PluginProcess {
        self.inner.proc.as_mut().expect("process is live")
    }

    pub fn timeout(&self) -> Duration {
        self.sup.spec.timeout
    }

    /// The exchange went wrong (EOF, timeout, bad data): kill the process and record why.
    /// The next `acquire` restarts it unless the budget is spent.
    pub fn fail(mut self, reason: &str) {
        let tail = self
            .inner
            .proc
            .as_ref()
            .map(PluginProcess::stderr_tail)
            .unwrap_or_default();
        self.inner.proc = None; // Drop kills the group
        self.sup
            .record_crash(&mut self.inner, format!("{reason}{tail}"));
    }
}

#[cfg(test)]
mod tests {
    // `shutdown_all()` kills every plugin process group of the process, so tests that start
    // processes must not overlap with the one that calls it (tests run in parallel threads).
    static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    use super::*;

    fn spec(dir: &Path, script: &str) -> PluginProcessSpec {
        PluginProcessSpec {
            plugin: "p".into(),
            name: "s".into(),
            command: PathBuf::from("/bin/sh"),
            args: vec!["-c".into(), script.into()],
            env: BTreeMap::new(),
            pass_env: vec![],
            cwd: dir.to_path_buf(),
            timeout: Duration::from_secs(5),
            log_path: dir.join("logs/s.log"),
        }
    }

    fn fake_parent(k: &str) -> Option<String> {
        Some(
            match k {
                "PATH" => "/usr/bin:/bin",
                "HOME" => "/home/x",
                "LANG" => "C",
                "LC_ALL" => "C",
                "TERM" => "xterm",
                "TMPDIR" => "/tmp",
                "ANTHROPIC_API_KEY" => "sk-ant-1",
                "OPENAI_API_KEY" => "sk-1",
                "GITHUB_TOKEN" => "ghp_1",
                "MY_SECRET" => "s",
                "DB_PASSWORD" => "pw",
                "AWS_ACCESS_KEY_ID" => "AKIA",
                "AWS_SECRET_ACCESS_KEY" => "x",
                "SOME_OTHER_VAR" => "v",
                "EXTRA_OK" => "yes",
                _ => return None,
            }
            .to_string(),
        )
    }

    #[test]
    fn env_is_scrubbed_and_allowlisted() {
        let t = tempfile::tempdir().unwrap();
        let mut s = spec(t.path(), "true");
        let env = scrubbed_env(&s, &fake_parent);
        let keys: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "HOME",
                "LANG",
                "LC_ALL",
                "PATH",
                "PYTHONDONTWRITEBYTECODE",
                "TERM",
                "TMPDIR"
            ]
        );
        for secret in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "GITHUB_TOKEN",
            "MY_SECRET",
            "DB_PASSWORD",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "SOME_OTHER_VAR",
        ] {
            assert!(!env.contains_key(secret), "{secret} leaked");
        }
        // opt-in through permissions.env (even a secret-looking name), plus the literal table
        s.pass_env = vec![
            "EXTRA_OK".into(),
            "GITHUB_TOKEN".into(),
            "NOT_SET".into(),
            "bad name".into(),
        ];
        s.env.insert("LOG_LEVEL".into(), "warn".into());
        let env = scrubbed_env(&s, &fake_parent);
        assert_eq!(env["EXTRA_OK"], "yes");
        assert_eq!(env["GITHUB_TOKEN"], "ghp_1");
        assert_eq!(env["LOG_LEVEL"], "warn");
        assert!(!env.contains_key("ANTHROPIC_API_KEY"));
        assert!(!env.contains_key("NOT_SET") && !env.contains_key("bad name"));
        assert_eq!(env["PYTHONDONTWRITEBYTECODE"], "1");
        // the manifest may override it
        s.env
            .insert("PYTHONDONTWRITEBYTECODE".into(), String::new());
        assert_eq!(
            scrubbed_env(&s, &fake_parent)["PYTHONDONTWRITEBYTECODE"],
            ""
        );
    }

    #[test]
    fn restart_text_matches_the_real_policy() {
        let again = restart_followup(true);
        assert!(again.contains("restarted on the next call"), "{again}");
        assert!(again.contains(RESTART_POLICY), "{again}");
        let done = restart_followup(false);
        assert!(done.contains("will not be restarted"), "{done}");
        // Only restarting the process (or a changed plugin set) brings it back, not a new chat.
        assert!(!done.contains("new session"), "{done}");
        assert!(!RESTART_POLICY.contains("new session"));
        // The failed case must not promise another start.
        assert!(!done.contains("will be restarted"), "{done}");
    }

    #[test]
    fn windows_children_also_get_what_node_needs() {
        let t = tempfile::tempdir().unwrap();
        let s = spec(t.path(), "true");
        let parent = |k: &str| match k {
            "SYSTEMROOT" | "LOCALAPPDATA" | "PROGRAMFILES(X86)" => Some(format!("C:\\{k}")),
            "PATH" => Some("C:\\Windows".to_string()),
            "GITHUB_TOKEN" => Some("ghp_1".to_string()),
            _ => None,
        };
        let env = scrubbed_env_for(&s, &parent, true);
        let keys: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "LOCALAPPDATA",
                "PATH",
                "PROGRAMFILES(X86)",
                "PYTHONDONTWRITEBYTECODE",
                "SYSTEMROOT"
            ]
        );
        assert!(scrubbed_env_for(&s, &parent, false)
            .keys()
            .eq(["PATH", "PYTHONDONTWRITEBYTECODE"]));
        for k in WINDOWS_BASE_ENV {
            assert!(!crate::mcp::is_secret_name(k), "{k}");
        }
    }

    /// `npx` on Windows is `npx.cmd`, next to an extensionless Git Bash script of the same name.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_cmd_launcher_is_found_and_started_like_npx() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let bin = t.path().join("node dir");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("fake"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::write(
            bin.join("fake.cmd"),
            "@echo off\r\necho args=%*\r\necho root=%SYSTEMROOT%\r\nset /p line=\r\necho got=%line%\r\n",
        )
        .unwrap();
        let path = std::env::join_paths([&bin]).unwrap();
        let command = crate::mcp::find_on_path("fake", Some(&path)).unwrap();
        assert_eq!(command, bin.join("fake.cmd"));
        let mut s = spec(t.path(), "");
        s.command = command;
        s.args = vec![
            "-y".into(),
            "@scope/pkg@1.0.0".into(),
            "C:\\a b\\data/output".into(),
        ];
        let mut p = PluginProcess::spawn(&s, &|k| std::env::var(k).ok()).unwrap();
        let args = p.recv_line(4096).await.unwrap().unwrap();
        assert_eq!(
            args.trim(),
            "args=-y @scope/pkg@1.0.0 \"C:\\a b\\data/output\""
        );
        let root = p.recv_line(4096).await.unwrap().unwrap();
        assert!(
            root.trim().len() > "root=".len() && !root.contains('%'),
            "{root}"
        );
        // stdin reaches what the launcher runs (`set /p` wants a CRLF line)
        p.send_line("hello\r").await.unwrap();
        assert_eq!(
            p.recv_line(4096).await.unwrap().unwrap().trim(),
            "got=hello"
        );
        p.stop(Duration::from_secs(2)).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_really_gets_an_empty_environment() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("env.txt");
        let mut s = spec(t.path(), &format!("env > {}", out.display()));
        s.env.insert("FROM_MANIFEST".into(), "1".into());
        let sup = Supervisor::new(
            s,
            SupervisorOptions {
                env_source: Some(Arc::new(fake_parent)),
                ..Default::default()
            },
        );
        drop(sup.acquire().await.unwrap());
        for _ in 0..100 {
            if out.exists() && std::fs::metadata(&out).unwrap().len() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let env = std::fs::read_to_string(&out).unwrap();
        assert!(
            env.contains("FROM_MANIFEST=1") && env.contains("HOME=/home/x"),
            "{env}"
        );
        for bad in [
            "ANTHROPIC",
            "OPENAI",
            "GITHUB_TOKEN",
            "MY_SECRET",
            "DB_PASSWORD",
            "AWS_",
            "SOME_OTHER_VAR",
        ] {
            assert!(!env.contains(bad), "{bad} reached the child: {env}");
        }
    }

    #[test]
    fn secret_name_patterns() {
        for n in [
            "FOO_API_KEY",
            "GITHUB_TOKEN",
            "X_SECRET",
            "DB_PASSWORD",
            "PASSWORD",
            "AWS_REGION",
            "ANTHROPIC_BASE_URL",
            "OPENAI_ORG",
            "api_key",
            "STRIPE_KEY",
            "MY_PASSWORD_FILE",
        ] {
            assert!(is_secret_name(n), "{n}");
        }
        for n in [
            "PATH",
            "HOME",
            "LANG",
            "LC_ALL",
            "TERM",
            "TMPDIR",
            "LOG_LEVEL",
            "EDITOR",
        ] {
            assert!(!is_secret_name(n), "{n}");
        }
    }

    #[test]
    fn log_rotation_keeps_two_old_files() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("logs/a.log");
        let mut l = RotatingLog::open(&p, 100, 2).unwrap();
        for i in 0..10 {
            l.write(format!("{i}{}\n", "x".repeat(59)).as_bytes())
                .unwrap();
        }
        assert!(p.exists());
        assert!(PathBuf::from(format!("{}.1", p.display())).exists());
        assert!(PathBuf::from(format!("{}.2", p.display())).exists());
        assert!(!PathBuf::from(format!("{}.3", p.display())).exists());
        for suffix in ["", ".1", ".2"] {
            let len = std::fs::metadata(format!("{}{suffix}", p.display()))
                .unwrap()
                .len();
            assert!(len <= 100, "{suffix}: {len}");
        }
        // newest data is in the live file
        let live = std::fs::read_to_string(&p).unwrap();
        assert!(live.starts_with('9'), "{live}");
        // reopening appends
        drop(l);
        let mut l = RotatingLog::open(&p, 100, 2).unwrap();
        l.write(b"z\n").unwrap();
        assert!(std::fs::read_to_string(&p).unwrap().ends_with("z\n"));
    }

    #[cfg(unix)]
    fn alive(pid: i32) -> bool {
        // A zombie awaiting reaping by init counts as dead.
        match std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
        {
            Ok(o) => {
                let s = String::from_utf8_lossy(&o.stdout);
                let s = s.trim();
                !s.is_empty() && !s.starts_with('Z')
            }
            // SAFETY: signal 0 only checks existence.
            Err(_) => unsafe { libc::kill(pid, 0) == 0 },
        }
    }

    #[cfg(unix)]
    async fn wait_dead(pid: i32) -> bool {
        for _ in 0..60 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    #[cfg(unix)]
    async fn read_pid(path: &Path) -> i32 {
        for _ in 0..100 {
            if let Ok(s) = std::fs::read_to_string(path) {
                if let Ok(p) = s.trim().parse() {
                    return p;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("pid file never appeared");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_kills_the_whole_process_group() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let pidfile = t.path().join("child.pid");
        let script = format!("sleep 300 & echo $! > {}; wait", pidfile.display());
        let sup = Supervisor::new(
            spec(t.path(), &script),
            SupervisorOptions {
                policy: RestartPolicy {
                    stop_grace: Duration::from_millis(100),
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        assert_eq!(sup.status().state, ProcessState::NotStarted);
        assert!(
            !t.path().join("logs").exists(),
            "lazy: nothing before acquire"
        );
        let g = sup.acquire().await.unwrap();
        assert!(g.fresh);
        drop(g);
        let child = read_pid(&pidfile).await;
        assert!(alive(child));
        assert_eq!(sup.status().state, ProcessState::Running);
        sup.stop().await;
        assert!(wait_dead(child).await, "grandchild survived stop");
        assert_eq!(sup.status().state, ProcessState::NotStarted);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn drop_and_shutdown_all_kill_the_group() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let pidfile = t.path().join("c.pid");
        let script = format!("sleep 300 & echo $! > {}; wait", pidfile.display());
        let sup = Supervisor::new(spec(t.path(), &script), SupervisorOptions::default());
        drop(sup.acquire().await.unwrap());
        let child = read_pid(&pidfile).await;
        drop(sup); // Inner dropped -> PluginProcess::drop
        assert!(wait_dead(child).await, "grandchild survived drop");

        let pidfile = t.path().join("d.pid");
        let script = format!("sleep 300 & echo $! > {}; wait", pidfile.display());
        let sup = Supervisor::new(spec(t.path(), &script), SupervisorOptions::default());
        drop(sup.acquire().await.unwrap());
        let child = read_pid(&pidfile).await;
        shutdown_all();
        assert!(wait_dead(child).await, "grandchild survived shutdown_all");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restart_budget_then_failed_then_reset() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let sup = Supervisor::new(
            spec(t.path(), "echo boom >&2; exit 3"),
            SupervisorOptions {
                policy: RestartPolicy {
                    max_restarts: 2,
                    window: Duration::from_secs(60),
                    stop_grace: Duration::from_millis(50),
                },
                ..Default::default()
            },
        );
        // initial start + 2 restarts are allowed; each time the process dies by itself
        for round in 1..=3 {
            let g = sup
                .acquire()
                .await
                .unwrap_or_else(|e| panic!("round {round}: {e}"));
            assert!(g.fresh, "round {round}");
            drop(g);
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        // the 4th acquire sees the 3rd death: the budget (2 restarts) is spent
        let e = sup.acquire().await.err().expect("must fail now");
        assert!(
            e.message.contains("exited") || e.message.contains("failed"),
            "{e}"
        );
        let st = sup.status();
        assert_eq!(st.state, ProcessState::Failed);
        let le = st.last_error.unwrap();
        assert!(le.contains("boom") && le.contains("last error"), "{le}");
        // one notice only
        assert!(sup.take_failure_notice().unwrap().contains("p/s"));
        assert!(sup.take_failure_notice().is_none());
        // stays failed
        assert!(sup.acquire().await.is_err());
        // plugin enable / restart clears it
        sup.reset().await;
        assert_eq!(sup.status().state, ProcessState::NotStarted);
        assert!(sup.acquire().await.unwrap().fresh);
        // the stderr text went to the log
        tokio::time::sleep(Duration::from_millis(200)).await;
        let log = std::fs::read_to_string(t.path().join("logs/s.log")).unwrap();
        assert!(log.contains("boom") && log.contains("started"), "{log}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_failure_and_pre_spawn_veto_mark_failed() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let mut s = spec(t.path(), "true");
        s.command = t.path().join("does-not-exist");
        let sup = Supervisor::new(s, SupervisorOptions::default());
        let e = sup.acquire().await.err().unwrap();
        assert!(e.message.contains("cannot start"), "{e}");
        assert_eq!(sup.status().state, ProcessState::Failed);

        let sup = Supervisor::new(
            spec(t.path(), "true"),
            SupervisorOptions {
                pre_spawn: Some(Arc::new(|| Err("files changed since install".into()))),
                ..Default::default()
            },
        );
        let e = sup.acquire().await.err().unwrap();
        assert!(e.message.contains("files changed"), "{e}");
        assert!(sup.status().pid.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn line_io_and_fail_restarts() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let sup = Supervisor::new(
            spec(t.path(), "while read l; do echo \"echo:$l\"; done"),
            SupervisorOptions::default(),
        );
        let mut g = sup.acquire().await.unwrap();
        g.process().send_line("hi").await.unwrap();
        let l = tokio::time::timeout(Duration::from_secs(5), g.process().recv_line(1024))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(l.as_deref(), Some("echo:hi"));
        let gen1 = g.generation;
        g.fail("test says so");
        assert_eq!(sup.status().state, ProcessState::NotStarted);
        let g = sup.acquire().await.unwrap();
        assert!(g.fresh && g.generation > gen1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clean_stop_does_not_spend_restart_budget() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let sup = Supervisor::new(
            spec(t.path(), "sleep 300"),
            SupervisorOptions {
                policy: RestartPolicy {
                    max_restarts: 2,
                    window: Duration::from_secs(60),
                    stop_grace: Duration::from_millis(50),
                },
                ..Default::default()
            },
        );
        for round in 1..=3 {
            let g = sup.acquire().await.unwrap();
            assert!(g.fresh, "round {round}");
            assert_eq!(sup.status().restarts, 0, "round {round}");
            drop(g);
            sup.stop().await;
            assert_eq!(sup.status().state, ProcessState::NotStarted);
        }
        let g = sup.acquire().await.unwrap();
        assert_eq!(sup.status().restarts, 0);
        g.fail("one crash");
        assert_eq!(sup.status().state, ProcessState::NotStarted);
        let g = sup.acquire().await.unwrap();
        assert!(g.fresh);
        assert_eq!(sup.status().restarts, 1);
        drop(g);
        sup.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_after_unexpected_exit_keeps_restart_count() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let sup = Supervisor::new(
            spec(t.path(), "exit 1"),
            SupervisorOptions {
                policy: RestartPolicy {
                    max_restarts: 2,
                    window: Duration::from_secs(60),
                    stop_grace: Duration::from_millis(50),
                },
                ..Default::default()
            },
        );
        let g = sup.acquire().await.unwrap();
        let pid = sup.status().pid.unwrap();
        drop(g);
        assert!(wait_dead(pid as i32).await);
        sup.stop().await;
        let g = sup.acquire().await.unwrap();
        assert!(g.fresh);
        assert_eq!(sup.status().restarts, 1);
        drop(g);
        sup.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unset_credential_is_logged_and_noticed_once() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        let mut s = spec(t.path(), "sleep 300");
        s.pass_env = vec!["GITHUB_TOKEN".into(), "OPTIONAL_SETTING".into()];
        let log = s.log_path.clone();
        let sup = Supervisor::new(
            s,
            SupervisorOptions {
                env_source: Some(Arc::new(|_: &str| None)),
                ..Default::default()
            },
        );
        drop(sup.acquire().await.unwrap());
        let n = sup.take_env_notice().unwrap();
        assert!(n.contains("plugin env p GITHUB_TOKEN="), "{n}");
        assert!(!n.contains("OPTIONAL_SETTING"), "{n}");
        sup.stop().await;
        drop(sup.acquire().await.unwrap());
        assert!(sup.take_env_notice().is_none());
        sup.stop().await;
        let log = std::fs::read_to_string(log).unwrap();
        assert!(log.contains("GITHUB_TOKEN not set"), "{log}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_oversized_line_is_skipped_even_when_reads_are_cancelled() {
        let _serial = SERIAL.lock().await;
        let t = tempfile::tempdir().unwrap();
        // The long line arrives in two parts with a pause in between.
        let script = "printf 'HEAD'; head -c 20000 /dev/zero | tr '\\0' x; sleep 1; \
                      head -c 20000 /dev/zero | tr '\\0' y; printf 'TAIL\\nnext\\n'; sleep 300";
        let sup = Supervisor::new(spec(t.path(), script), SupervisorOptions::default());
        let mut g = sup.acquire().await.unwrap();
        let mut cancelled = 0;
        let first = loop {
            let read = g.process().recv_line_or_skip(1000);
            match tokio::time::timeout(Duration::from_millis(100), read).await {
                Ok(r) => break r.unwrap().unwrap(),
                Err(_) => cancelled += 1,
            }
        };
        assert!(cancelled > 0);
        let Line::TooLong { head, tail } = first else {
            panic!("{first:?}")
        };
        assert!(head.starts_with("HEADx") && head.len() <= SKIPPED_KEEP);
        assert!(tail.ends_with("yTAIL") && tail.len() <= SKIPPED_KEEP);
        let next = g.process().recv_line_or_skip(1000).await.unwrap();
        assert_eq!(next, Some(Line::Text("next".into())));
    }
}
