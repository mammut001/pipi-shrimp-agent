//! Other coding agents on this machine, started as child processes.
//!
//! The table below was written from each tool's own `--help` (not from memory): how it takes one
//! prompt non-interactively, whether it can speak ACP, how it lists its models, and, only for tools
//! this was actually run with, the arguments that let it edit files unattended. Detection only
//! looks for the executable on PATH and runs nothing.
//!
//! An external agent always starts without the credentials and routing variables of the session
//! this process runs in (a child `claude` that inherited another agent's token answered 401), so it
//! uses its own saved login; nothing here reads or copies a credential.

use std::cell::Cell;
use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub struct KnownAgent {
    pub name: &'static str,
    /// The executable name looked up on PATH.
    pub binary: &'static str,
    /// How to run one prompt without the interactive UI.
    pub headless: &'static str,
    /// The argument that starts an ACP (Agent Client Protocol) server, if the tool has one.
    pub acp: Option<&'static str>,
    /// How the tool lists the models it can use, if it can.
    pub models: Option<&'static str>,
    /// The arguments for one prompt that may edit files and run commands without asking, `{prompt}`
    /// standing for the task. Only filled in for tools this was actually run with; `pipishrimp relay`
    /// refuses the others rather than guess flags that give a stranger write access.
    pub unattended: Option<&'static [&'static str]>,
    /// Extra arguments that make the tool print one JSON event per line. Only for tools this was
    /// run and checked with (`--output-format stream-json`); the others are `None` rather than a
    /// flag that was never tried. Claude Code refuses stream-json with `-p` without `--verbose`.
    pub stream_args: Option<&'static [&'static str]>,
    /// The flag that picks the model for one run (`--model`), for the tools that have one and
    /// were checked to accept the names their own model list prints.
    pub model_flag: Option<&'static str>,
}

pub const KNOWN: &[KnownAgent] = &[
    KnownAgent {
        name: "Claude Code",
        binary: "claude",
        headless: "claude -p <prompt>",
        acp: None,
        models: None,
        unattended: Some(&["-p", "{prompt}", "--permission-mode", "auto"]),
        stream_args: Some(&["--output-format", "stream-json", "--verbose"]),
        model_flag: Some("--model"),
    },
    KnownAgent {
        name: "Codex",
        binary: "codex",
        headless: "codex exec <prompt>",
        acp: None,
        models: None,
        // Writes only in the working directory and /tmp, has no network unless ~/.codex/config.toml
        // allows it, and cannot commit in a worktree (relay commits).
        unattended: Some(&["exec", "--sandbox", "workspace-write", "{prompt}"]),
        stream_args: Some(&["--json"]),
        model_flag: Some("--model"),
    },
    KnownAgent {
        name: "Antigravity",
        binary: "agy",
        headless: "agy -p <prompt>",
        acp: Some("agy acp"),
        models: Some("agy models"),
        unattended: Some(&["-p", "{prompt}", "--mode", "auto"]),
        stream_args: Some(&["--output-format", "stream-json"]),
        model_flag: Some("--model"),
    },
    KnownAgent {
        name: "Grok",
        binary: "grok",
        headless: "grok -p <prompt>",
        acp: None,
        models: Some("grok models"),
        unattended: Some(&[
            "-p",
            "{prompt}",
            "--permission-mode",
            "auto",
            "--sandbox",
            "workspace",
            // By default it waits 600 s for commands it left running, then exits 1.
            "--background-wait-timeout",
            "120",
        ]),
        stream_args: Some(&["--output-format", "stream-json"]),
        model_flag: Some("--model"),
    },
    KnownAgent {
        name: "opencode",
        binary: "opencode",
        headless: "opencode run <prompt>",
        acp: Some("opencode acp"),
        models: Some("opencode models"),
        unattended: None,
        stream_args: None,
        model_flag: None,
    },
    KnownAgent {
        name: "Cursor Agent",
        binary: "cursor-agent",
        headless: "cursor-agent -p <prompt>",
        acp: None,
        models: Some("cursor-agent models"),
        // After its last turn it waits for the shells it left in the background and prints the
        // result only then; the hidden `--background-shell-timeout` (seconds) ends that wait.
        unattended: Some(&[
            "-p",
            "{prompt}",
            "--force",
            "--sandbox",
            "enabled",
            "--background-shell-timeout",
            "120",
        ]),
        stream_args: Some(&["--output-format", "stream-json"]),
        model_flag: Some("--model"),
    },
    KnownAgent {
        name: "Qwen Code",
        binary: "qwen",
        headless: "qwen -p <prompt>",
        acp: None,
        models: None,
        unattended: None,
        stream_args: None,
        model_flag: None,
    },
    KnownAgent {
        name: "GitHub Copilot CLI",
        binary: "copilot",
        headless: "copilot -p <prompt>",
        acp: Some("copilot --acp"),
        models: None,
        unattended: None,
        stream_args: None,
        model_flag: None,
    },
];

pub struct Found {
    pub agent: &'static KnownAgent,
    pub path: PathBuf,
    pub version: Option<String>,
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// The known agents whose executable is in one of the directories of `path_var`. Runs nothing.
pub fn scan(path_var: &OsStr) -> Vec<Found> {
    let dirs: Vec<PathBuf> = std::env::split_paths(path_var).collect();
    KNOWN
        .iter()
        .filter_map(|agent| {
            let path = dirs
                .iter()
                .map(|d| d.join(agent.binary))
                .find(|p| is_executable(p))?;
            Some(Found {
                agent,
                path,
                version: None,
            })
        })
        .collect()
}

/// Git exports these to shell aliases and hooks. Left set, git run in another directory still
/// acts on the repository, index and files they name: the user's, not a worktree of ours.
pub const GIT_REPO_VARS: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
];

/// `git` that finds its repository from its directory only.
fn git_program() -> Command {
    let mut command = Command::new("git");
    for var in GIT_REPO_VARS {
        command.env_remove(var);
    }
    command
}

/// A command for an external agent: no stdin, and without the credentials and routing variables of the
/// session this process runs in (a child `claude` that inherited another agent's token answered 401).
pub fn clean_command(path: &Path) -> Command {
    let mut command = Command::new(path);
    command.stdin(Stdio::null());
    for var in GIT_REPO_VARS {
        command.env_remove(var);
    }
    // `vars_os`: `vars` panics on a variable that is not Unicode.
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy();
        if key.starts_with("ANTHROPIC_")
            || key.starts_with("CLAUDE")
            || key.starts_with("AI_AGENT")
            || key.starts_with("OPENAI_")
        {
            command.env_remove(&name);
        }
    }
    command
}

/// `<tool> --version`, started like the relay starts external agents: no stdin, and without the
/// credentials and routing variables of whatever session this process runs in. Gives up after `limit`.
pub fn probe_version(path: &Path, limit: Duration) -> Option<String> {
    let mut command = clean_command(path);
    command
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().ok()?;
    let start = Instant::now();
    loop {
        match child.try_wait().ok()? {
            Some(_) => break,
            None if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    let out = child.wait_with_output().ok()?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(80).collect())
}

// ---------------------------------------------------------------------------------------------
// Running one

pub fn known(binary: &str) -> Option<&'static KnownAgent> {
    KNOWN.iter().find(|a| a.binary == binary)
}

pub struct Outcome {
    pub exit: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    /// Stopped because stdout was silent for the idle limit (`run_watched`). A time limit or
    /// cancel leaves this false. Stderr does not count as activity.
    pub stalled: bool,
}

impl Outcome {
    pub fn output(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

#[cfg(unix)]
fn own_pgid() -> u32 {
    // SAFETY: plain syscall with no pointers or side effects.
    unsafe { libc::getpgrp() as u32 }
}

#[cfg(unix)]
fn signal_group(pgid: u32) {
    if pgid <= 1 || pgid == own_pgid() || pgid > i32::MAX as u32 {
        return;
    }
    // SAFETY: plain syscall; a negative pgid addresses that process group.
    unsafe {
        libc::kill(-(pgid as i32), libc::SIGKILL);
    }
}

#[cfg(unix)]
fn process_table() -> Option<String> {
    let out = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Whether the process group still has a member.
#[cfg(unix)]
fn group_exists(pgid: u32) -> bool {
    // SAFETY: plain syscall; signal 0 only asks.
    pgid > 1 && pgid <= i32::MAX as u32 && unsafe { libc::kill(-(pgid as i32), 0) == 0 }
}

/// Process groups of all descendants of the members of group `root` in
/// `ps -A -o pid=,ppid=,pgid=` output, never including 0, 1, `root`, or relay's own group `own`.
/// The member that `root` is named after can be gone.
#[cfg(unix)]
fn descendant_groups(root: u32, ps_output: &str, own: u32) -> Vec<u32> {
    if root <= 1 {
        return Vec::new();
    }
    let mut children: std::collections::HashMap<u32, Vec<(u32, u32)>> =
        std::collections::HashMap::new();
    let mut stack = Vec::new();
    for line in ps_output.lines() {
        let mut parts = line.split_whitespace();
        let (Some(pid), Some(ppid), Some(pgid)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid), Ok(pgid)) =
            (pid.parse::<u32>(), ppid.parse::<u32>(), pgid.parse::<u32>())
        else {
            continue;
        };
        if pid <= 1 {
            continue;
        }
        children.entry(ppid).or_default().push((pid, pgid));
        if pgid == root {
            stack.push(pid);
        }
    }
    let mut seen: std::collections::HashSet<u32> = stack.iter().copied().collect();
    let mut groups = Vec::new();
    while let Some(parent) = stack.pop() {
        let Some(kids) = children.get(&parent) else {
            continue;
        };
        for &(pid, pgid) in kids {
            if seen.insert(pid) {
                stack.push(pid);
                if pgid > 1 && pgid != own && pgid != root && !groups.contains(&pgid) {
                    groups.push(pgid);
                }
            }
        }
    }
    groups
}

#[cfg(unix)]
fn kill_group(pid: u32) {
    if pid <= 1 {
        return;
    }
    let own = own_pgid();
    if pid == own {
        return;
    }
    // Look twice before killing the root group so children started during the first pass are
    // caught before they lose their parent process id.
    let mut killed = Vec::new();
    for _ in 0..2 {
        if let Some(table) = process_table() {
            for pgid in descendant_groups(pid, &table, own) {
                if !killed.contains(&pgid) {
                    signal_group(pgid);
                    killed.push(pgid);
                }
            }
        }
    }
    signal_group(pid);
}

#[cfg(not(unix))]
fn signal_group(_pgid: u32) {}

#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

#[cfg(unix)]
static LIVE_GROUPS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
struct LiveGroup {
    pid: u32,
    armed: bool,
}

#[cfg(unix)]
impl LiveGroup {
    fn new(pid: u32) -> Self {
        if let Ok(mut groups) = LIVE_GROUPS.lock() {
            groups.push(pid);
        }
        Self { pid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for LiveGroup {
    fn drop(&mut self) {
        if self.armed {
            kill_group(self.pid);
        }
        if let Ok(mut groups) = LIVE_GROUPS.lock() {
            groups.retain(|p| *p != self.pid);
        }
    }
}

/// Kill every process group started by `run_limited` / `run_watched` that is still running.
/// Call only when the process is about to exit (for example on a second Ctrl-C or SIGTERM).
pub fn kill_live_groups() {
    #[cfg(unix)]
    {
        let pids = LIVE_GROUPS
            .lock()
            .map_or_else(|_| Vec::new(), |g| g.clone());
        for pid in pids {
            kill_group(pid);
        }
    }
}

/// How often a running child is checked. A streamed line wakes the waiter sooner than this.
const POLL: Duration = Duration::from_millis(25);
/// `run_watched` keeps the tail of stdout so a long run cannot fill memory.
const STDOUT_CAP: usize = 16 * 1024 * 1024;
/// `append_capped` may grow this far past [`STDOUT_CAP`] before cutting back to the cap.
/// Cutting on every line once the cap is reached moves the whole 16 MiB each time.
const STDOUT_SLACK: usize = STDOUT_CAP;
/// A line with no newline is handed over here so one binary blob cannot grow the buffer forever.
pub(crate) const LINE_CAP: usize = 4 * 1024 * 1024;
/// Fixed per-line accounting overhead in `LineBus` so many empty lines still hit the cap.
const LINE_OVERHEAD: usize = 64;
/// A child that prints without pausing (`yes`) must not keep a drain running so long that the
/// time limit and cancel are never looked at.
const DRAIN_SLICE: Duration = Duration::from_millis(100);
/// After the child was killed, copy a leftover stdout flood only this long. Then the bus is
/// closed so the reader can leave a full queue. A normal exit uses [`REST_GRACE`]: on a loaded
/// machine the final result event is still in the pipe after a few hundred milliseconds.
const REST_BUDGET: Duration = Duration::from_millis(400);
/// After a normal exit, keep taking stdout lines for this long while they are still arriving.
const REST_GRACE: Duration = Duration::from_secs(5);
/// After the direct child has been reaped or killed, wait at most this long for its pipes.
/// A descendant that left the process group (`setsid`, a detached grandchild; on Windows any
/// grandchild) still holds the pipe, and joining the reader would wait until that process exits.
/// Same bound as `completion/acceptance.rs`. Never kill a process outside the group.
const PIPE_WAIT: Duration = Duration::from_secs(2);
/// Newest queued lines handed to `on_line` when abandoning a flood. The result event is at
/// the end; walking every queued `y\n` would spend the copy budget again.
const ABANDON_KEEP: usize = 4096;

struct StopFlags {
    exit: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    stalled: bool,
    /// Stopped because it stayed alive after its final result (`run_watched_until_result`).
    lingered: bool,
    /// When the direct child was reaped or killed. Pipe reads are bounded from here.
    at: Instant,
}

impl StopFlags {
    fn exited(code: Option<i32>) -> Self {
        Self {
            exit: code,
            timed_out: false,
            cancelled: false,
            stalled: false,
            lingered: false,
            at: Instant::now(),
        }
    }

    fn stopped(cancelled: bool) -> Self {
        Self {
            exit: None,
            timed_out: !cancelled,
            cancelled,
            stalled: false,
            lingered: false,
            at: Instant::now(),
        }
    }

    fn lingered() -> Self {
        Self {
            exit: None,
            timed_out: false,
            cancelled: false,
            stalled: false,
            lingered: true,
            at: Instant::now(),
        }
    }

    fn stalled() -> Self {
        Self {
            exit: None,
            timed_out: false,
            cancelled: false,
            stalled: true,
            lingered: false,
            at: Instant::now(),
        }
    }

    /// The child exited on its own. A kill (time limit, cancel, idle) keeps the short copy.
    fn graceful(&self) -> bool {
        !self.timed_out && !self.cancelled && !self.stalled && !self.lingered
    }

    fn outcome(self, stdout: String, stderr: String) -> Outcome {
        Outcome {
            exit: self.exit,
            stdout,
            stderr,
            timed_out: self.timed_out,
            cancelled: self.cancelled,
            stalled: self.stalled,
        }
    }
}

/// Run `command`, collecting stdout and stderr; stop it (and everything it started) when `limit`
/// passes or `cancel` is set. Never an idle stop (`stalled` is false); see [`run_watched`].
///
/// Once the direct child is gone, readers are waited on only for [`PIPE_WAIT`]. What they have
/// by then is the result; a reader still blocked on a pipe held open outside the process group
/// is left behind.
pub fn run_limited(
    command: Command,
    limit: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<Outcome> {
    let mut child = spawn_grouped(command)?;
    #[cfg(unix)]
    let mut group = LiveGroup::new(child.id());
    let out = spawn_collect(child.stdout.take());
    let err = spawn_collect(child.stderr.take());
    let start = Instant::now();
    let flags = loop {
        if let Some(flags) = reap_or_stop(&mut child, start, limit, cancel)? {
            break flags;
        }
        std::thread::sleep(POLL);
    };
    #[cfg(unix)]
    {
        group.disarm();
        drop(group);
    }
    let deadline = flags.at + PIPE_WAIT;
    Ok(flags.outcome(out.take_until(deadline), err.take_until(deadline)))
}

/// Like [`run_limited`], but hands every complete stdout line to `on_line` as it arrives.
///
/// `on_line` runs on this thread and returns true while the agent is waiting for a tool it
/// started; the idle limit does not count then, and starts again from the next line. Stderr is
/// not activity. `idle` of `None` never stops for silence. An idle stop is `stalled` (the time
/// limit is `timed_out`); the child is killed the same way either way. Bytes after the last
/// newline, including a run that ends without one, are delivered when the pipe closes or when
/// the wait below gives up on a pipe that stays open.
/// Stdout in the [`Outcome`] is lossy UTF-8 and keeps at most the last 16 MiB.
///
/// After the direct child is gone, a pipe held open outside the process group does not keep this
/// waiting: stdout is copied for [`REST_GRACE`] after a normal exit (or [`REST_BUDGET`] after a
/// kill) and at most [`PIPE_WAIT`] when nothing more is arriving, then the readers are left behind.
pub fn run_watched(
    command: Command,
    limit: Duration,
    idle: Option<Duration>,
    cancel: Option<&AtomicBool>,
    on_line: &mut dyn FnMut(&str) -> bool,
) -> std::io::Result<Outcome> {
    watch_child(command, limit, idle, cancel, None, on_line).map(|(outcome, _)| outcome)
}

/// Like [`run_watched`], for an agent that says when it is done: while the flag `on_line` keeps in
/// `result` is set, silence is no longer a stall. A child still alive after the grace that goes with
/// the flag (restarted by every further line) is stopped with its group, and the second value
/// returned is true. Its outcome has no exit code and neither `stalled` nor `timed_out`.
///
/// The second cell `on_line` keeps is how long the idle limit is still held off after a line it
/// returned false for: zero, unless something nobody waits for is running.
pub fn run_watched_until_result(
    command: Command,
    limit: Duration,
    idle: Option<Duration>,
    cancel: Option<&AtomicBool>,
    result: (&Cell<bool>, Duration, &Cell<Duration>),
    on_line: &mut dyn FnMut(&str) -> bool,
) -> std::io::Result<(Outcome, bool)> {
    watch_child(command, limit, idle, cancel, Some(result), on_line)
}

fn watch_child(
    command: Command,
    limit: Duration,
    idle: Option<Duration>,
    cancel: Option<&AtomicBool>,
    result: Option<(&Cell<bool>, Duration, &Cell<Duration>)>,
    on_line: &mut dyn FnMut(&str) -> bool,
) -> std::io::Result<(Outcome, bool)> {
    let mut child = spawn_grouped(command)?;
    #[cfg(unix)]
    let mut group = LiveGroup::new(child.id());
    let err = spawn_collect(child.stderr.take());
    let bus = Arc::new(LineBus::new());
    let reading = Arc::clone(&bus);
    let stdout_pipe = child.stdout.take();
    let out_thread = std::thread::spawn(move || {
        if let Some(pipe) = stdout_pipe {
            read_stdout_lines(pipe, &reading);
        }
        reading.close();
    });
    let start = Instant::now();
    // Before the first line the idle clock runs from the start. `None` means it is paused
    // because the last line said a tool is still running.
    let mut idle_since = Some(start);
    let mut stdout = String::new();
    let flags = {
        let mut watch = Watch {
            child: &mut child,
            start,
            limit,
            idle,
            cancel,
            bus: &bus,
            stdout: &mut stdout,
            on_line,
            idle_since: &mut idle_since,
            result,
            finished_at: None,
        };
        watch_loop(&mut watch)?
    };
    #[cfg(unix)]
    {
        group.disarm();
        drop(group);
    }
    take_rest(
        &bus,
        &out_thread,
        &mut stdout,
        on_line,
        flags.graceful(),
        flags.at,
    );
    // The line thread's bytes already live on `stdout` and the bus. Joining it would wait for
    // a grandchild that still holds the pipe.
    release_reader(out_thread);
    // The live buffer may still sit in the slack past the cap. The outcome is the tail, at the cap.
    trim_stdout(&mut stdout);
    let stderr_deadline = flags.at + PIPE_WAIT;
    let lingered = flags.lingered;
    Ok((
        flags.outcome(stdout, err.take_until(stderr_deadline)),
        lingered,
    ))
}

/// What [`on_next_spawn`] was given.
type OnSpawn = Box<dyn FnOnce(u32)>;

thread_local! {
    static NEXT_SPAWN: Cell<Option<OnSpawn>> = const { Cell::new(None) };
}

/// Call `f` with the process id (also the process group id on Unix) of the next child that
/// [`run_limited`] or [`run_watched`] starts on this thread, right after it started.
pub fn on_next_spawn(f: impl FnOnce(u32) + 'static) {
    NEXT_SPAWN.with(|next| next.set(Some(Box::new(f))));
}

fn spawn_grouped(mut command: Command) -> std::io::Result<Child> {
    // Taken first: a child that cannot start must not leave it for a later one.
    let then = NEXT_SPAWN.with(Cell::take);
    // Its own process group, so stopping it can stop whatever it started: a child left holding the
    // output pipe would make us wait for it long after the tool itself was killed.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(then) = then {
        then(child.id());
    }
    Ok(child)
}

/// Stdout or stderr bytes, written as they arrive so the caller can take them without waiting
/// for the pipe to close. The reader thread is the other owner; dropping it detaches the thread.
struct Collected {
    lock: Mutex<CollectState>,
    cv: Condvar,
}

struct CollectState {
    raw: Vec<u8>,
    /// Set when the pipe hits EOF, or when the caller has taken the bytes and left.
    done: bool,
}

struct Finish(Arc<Collected>);

impl Drop for Finish {
    fn drop(&mut self) {
        self.0.finish();
    }
}

impl Collected {
    fn new() -> Self {
        Self {
            lock: Mutex::new(CollectState {
                raw: Vec::new(),
                done: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// `false` once the caller has given up: the reader should drop the pipe and leave.
    fn append(&self, bytes: &[u8]) -> bool {
        let mut guard = lock_collect(&self.lock);
        if guard.done {
            return false;
        }
        guard.raw.extend_from_slice(bytes);
        // Past the cap, wait until the slack is used, then cut back to the cap in one move.
        if guard.raw.len() > STDOUT_CAP.saturating_add(STDOUT_SLACK) {
            trim_bytes(&mut guard.raw);
        }
        true
    }

    fn finish(&self) {
        let mut guard = lock_collect(&self.lock);
        guard.done = true;
        self.cv.notify_all();
    }
}

struct Collecting {
    shared: Arc<Collected>,
    thread: std::thread::JoinHandle<()>,
}

impl Collecting {
    /// Bytes read so far, once the pipe closes or `deadline` passes, whichever is first.
    /// A reader still blocked after that is detached; it no longer keeps these bytes.
    fn take_until(self, deadline: Instant) -> String {
        let Collecting { shared, thread } = self;
        let mut guard = lock_collect(&shared.lock);
        while !guard.done {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let waited = shared
                .cv
                .wait_timeout(guard, deadline.saturating_duration_since(now));
            let (next, status) = match waited {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = next;
            if status.timed_out() && !guard.done {
                break;
            }
        }
        let finished = guard.done;
        // Stop a reader we are about to leave from appending into a buffer nobody reads.
        guard.done = true;
        let mut raw = std::mem::take(&mut guard.raw);
        drop(guard);
        if finished || thread.is_finished() {
            let _ = thread.join();
        }
        trim_bytes(&mut raw);
        String::from_utf8_lossy(&raw).into_owned()
    }
}

fn spawn_collect<R: Read + Send + 'static>(pipe: Option<R>) -> Collecting {
    let shared = Arc::new(Collected::new());
    let writing = Arc::clone(&shared);
    let thread = std::thread::spawn(move || {
        let _finish = Finish(Arc::clone(&writing));
        if let Some(mut pipe) = pipe {
            let mut tmp = [0u8; 8192];
            loop {
                match pipe.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        // `false`: the caller already took the bytes and left. Drop the pipe.
                        if !writing.append(&tmp[..n]) {
                            break;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    });
    Collecting { shared, thread }
}

fn lock_collect(mutex: &Mutex<CollectState>) -> std::sync::MutexGuard<'_, CollectState> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// Join a reader that has already finished. Dropping the handle detaches one that is still
/// blocked in `read`: it holds no bytes the caller still needs.
fn release_reader(thread: std::thread::JoinHandle<()>) {
    if thread.is_finished() {
        let _ = thread.join();
    }
}

/// `Some` when the child has exited, hit `limit`, or `cancel` is set. The time limit loses to
/// cancel, matching the old `run_limited` loop. Idle is decided by the caller.
fn reap_or_stop(
    child: &mut Child,
    start: Instant,
    limit: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<Option<StopFlags>> {
    if let Some(status) = child.try_wait()? {
        // a background process it started (a dev server, a watcher) would otherwise hold the
        // output pipe open and keep us waiting for ever. The child is already reaped: what it
        // started itself in another session belongs to init now and is not found, but its group
        // keeps the number, so what a member that is left started there is.
        #[cfg(unix)]
        if group_exists(child.id()) {
            kill_group(child.id());
        }
        return Ok(Some(StopFlags::exited(status.code())));
    }
    let cancelled = cancel.is_some_and(|c| c.load(Ordering::Relaxed));
    if cancelled || start.elapsed() > limit {
        kill_like_limit(child);
        return Ok(Some(StopFlags::stopped(cancelled)));
    }
    Ok(None)
}

fn kill_like_limit(child: &mut Child) {
    kill_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

fn idle_hit(idle: Option<Duration>, since: Option<Instant>) -> bool {
    match (idle, since) {
        (Some(limit), Some(at)) => at.elapsed() >= limit,
        _ => false,
    }
}

struct Watch<'a> {
    child: &'a mut Child,
    start: Instant,
    limit: Duration,
    idle: Option<Duration>,
    cancel: Option<&'a AtomicBool>,
    bus: &'a LineBus,
    stdout: &'a mut String,
    on_line: &'a mut dyn FnMut(&str) -> bool,
    idle_since: &'a mut Option<Instant>,
    result: Option<(&'a Cell<bool>, Duration, &'a Cell<Duration>)>,
    /// The last line seen while the final result stands.
    finished_at: Option<Instant>,
}

impl Watch<'_> {
    fn pump(&mut self, raw: Vec<u8>) {
        let since = {
            let stdout = &mut *self.stdout;
            let on_line = &mut *self.on_line;
            hand_over(stdout, &raw, on_line)
        };
        *self.idle_since = since;
        if let Some((seen, _, held)) = self.result {
            // An instant still to come has no elapsed time.
            *self.idle_since = since.map(|at| at + held.get());
            self.finished_at = seen.get().then(Instant::now);
        }
    }

    fn drain_queued(&mut self) {
        // Bound the burst. A child that never pauses would otherwise keep this loop full,
        // and the time limit and cancel in the caller would not be checked.
        let deadline = Instant::now() + DRAIN_SLICE;
        loop {
            if Instant::now() >= deadline {
                break;
            }
            match self.bus.pop(None) {
                Popped::Line(raw) => self.pump(raw),
                Popped::Done | Popped::Empty => break,
            }
        }
    }

    /// True when a line was already queued. Pumping it restarts (or pauses) the idle clock, so
    /// the caller must not treat the silence as real.
    fn claim_queued(&mut self) -> bool {
        let popped = self.bus.pop(None);
        match popped {
            Popped::Line(raw) => {
                self.pump(raw);
                self.drain_queued();
                true
            }
            Popped::Done | Popped::Empty => false,
        }
    }
}

fn watch_loop(watch: &mut Watch<'_>) -> std::io::Result<StopFlags> {
    loop {
        // The time limit is checked even while lines are arriving, and before an idle verdict.
        if let Some(flags) = reap_or_stop(watch.child, watch.start, watch.limit, watch.cancel)? {
            return Ok(flags);
        }
        // Anything already split off the pipe is activity, even if this thread has not called
        // `on_line` for it yet. Idle must not win over a line sitting in the queue.
        if watch.claim_queued() {
            continue;
        }
        if let (Some(at), Some((_, grace, _))) = (watch.finished_at, watch.result) {
            if at.elapsed() >= grace {
                kill_like_limit(watch.child);
                return Ok(StopFlags::lingered());
            }
        } else if idle_hit(watch.idle, *watch.idle_since) {
            if let Some(flags) = reap_or_stop(watch.child, watch.start, watch.limit, watch.cancel)?
            {
                return Ok(flags);
            }
            if watch.claim_queued() {
                continue;
            }
            kill_like_limit(watch.child);
            return Ok(StopFlags::stalled());
        }
        let popped = watch.bus.pop(Some(POLL));
        match popped {
            Popped::Line(raw) => {
                watch.pump(raw);
                watch.drain_queued();
            }
            Popped::Empty => {}
            // Closed and empty: the next pop would return at once, so wait for the process.
            Popped::Done => std::thread::sleep(POLL),
        }
    }
}

fn take_rest(
    bus: &LineBus,
    thread: &std::thread::JoinHandle<()>,
    stdout: &mut String,
    on_line: &mut dyn FnMut(&str) -> bool,
    graceful: bool,
    stopped: Instant,
) {
    // A `yes` flood after a kill is millions of tiny lines: copy only [`REST_BUDGET`], then close
    // the bus so a reader blocked on a full queue can leave. A normal exit waits longer. Lines
    // that keep arriving are copied until [`REST_GRACE`]; a pipe that stays open and quiet is
    // given only until [`PIPE_WAIT`] from the child's exit (item: a setsid grandchild).
    let copy_deadline = Instant::now() + if graceful { REST_GRACE } else { REST_BUDGET };
    let pipe_deadline = stopped + PIPE_WAIT;
    loop {
        let now = Instant::now();
        if now >= copy_deadline {
            abandon(bus, thread, stdout, on_line);
            break;
        }
        // Past the pipe bound, take a line that is already queued (the stream is still moving)
        // but do not sit on a pipe that has gone quiet.
        if graceful && now >= pipe_deadline {
            let slice = Duration::from_millis(50).min(copy_deadline.saturating_duration_since(now));
            match bus.pop(Some(slice)) {
                Popped::Line(raw) => {
                    let _ = hand_over(stdout, &raw, on_line);
                    continue;
                }
                Popped::Done => break,
                Popped::Empty => {
                    if drain_if_finished(bus, thread, stdout, on_line) {
                        break;
                    }
                    // A line can land between the empty pop and the decision to stop.
                    match bus.pop(None) {
                        Popped::Line(raw) => {
                            let _ = hand_over(stdout, &raw, on_line);
                            continue;
                        }
                        Popped::Done => break,
                        Popped::Empty => {
                            abandon(bus, thread, stdout, on_line);
                            break;
                        }
                    }
                }
            }
        }
        let horizon = if graceful {
            copy_deadline.min(pipe_deadline)
        } else {
            copy_deadline
        };
        let wait = Duration::from_millis(50).min(horizon.saturating_duration_since(Instant::now()));
        match bus.pop(Some(wait)) {
            Popped::Line(raw) => {
                let _ = hand_over(stdout, &raw, on_line);
            }
            Popped::Done => break,
            Popped::Empty => {
                if drain_if_finished(bus, thread, stdout, on_line) {
                    break;
                }
                if !graceful && Instant::now() >= copy_deadline {
                    abandon(bus, thread, stdout, on_line);
                    break;
                }
            }
        }
    }
}

/// Stop the reader and hand over lines it already split off. A finished reader's queue is
/// taken in full up to [`ABANDON_KEEP`] (a flood keeps the newest lines, where a result
/// event is). A reader still blocked in `read` is not joined.
fn abandon(
    bus: &LineBus,
    thread: &std::thread::JoinHandle<()>,
    stdout: &mut String,
    on_line: &mut dyn FnMut(&str) -> bool,
) {
    deliver_taken(bus.close_and_take(), stdout, on_line);
    // The reader may publish the chunk it just read once it sees `done`, then exit.
    // Take that too. If it is still blocked in `read`, this is empty and we do not wait.
    if thread.is_finished() {
        deliver_taken(bus.take_leftover(), stdout, on_line);
    }
}

fn deliver_taken(taken: Taken, stdout: &mut String, on_line: &mut dyn FnMut(&str) -> bool) {
    for line in taken.lines {
        let _ = hand_over(stdout, &line, on_line);
    }
    if let Some(line) = taken.staged {
        let _ = hand_over(stdout, &line, on_line);
    }
    if !taken.tail.is_empty() {
        let _ = hand_over(stdout, &taken.tail, on_line);
    }
}

/// `true` when the reader has finished. Every line it queued is handed over first.
fn drain_if_finished(
    bus: &LineBus,
    thread: &std::thread::JoinHandle<()>,
    stdout: &mut String,
    on_line: &mut dyn FnMut(&str) -> bool,
) -> bool {
    if !thread.is_finished() {
        return false;
    }
    loop {
        match bus.pop(None) {
            Popped::Line(raw) => {
                let _ = hand_over(stdout, &raw, on_line);
            }
            _ => return true,
        }
    }
}

fn hand_over(
    stdout: &mut String,
    raw: &[u8],
    on_line: &mut dyn FnMut(&str) -> bool,
) -> Option<Instant> {
    append_capped(stdout, raw);
    let text = line_text(raw);
    if on_line(&text) {
        None
    } else {
        Some(Instant::now())
    }
}

fn append_capped(buf: &mut String, raw: &[u8]) {
    buf.push_str(&String::from_utf8_lossy(raw));
    // Past the cap, wait until the slack is used, then cut back to the cap in one move.
    if buf.len() > STDOUT_CAP.saturating_add(STDOUT_SLACK) {
        trim_stdout(buf);
    }
}

/// Keep the last [`STDOUT_CAP`] bytes. The cut moves forward to a char boundary so a multibyte
/// character is not split. A buffer still inside the slack is cut here too: the outcome must
/// not be larger than the cap.
fn trim_stdout(buf: &mut String) {
    if buf.len() <= STDOUT_CAP {
        return;
    }
    let mut at = buf.len() - STDOUT_CAP;
    while at < buf.len() && !buf.is_char_boundary(at) {
        at += 1;
    }
    buf.drain(..at);
}

/// Keep the last [`STDOUT_CAP`] bytes without splitting a valid UTF-8 character.
fn trim_bytes(buf: &mut Vec<u8>) {
    if buf.len() <= STDOUT_CAP {
        return;
    }
    let at = skip_split_utf8(buf, buf.len() - STDOUT_CAP);
    buf.drain(..at);
}

fn utf8_width(lead: u8) -> usize {
    match lead {
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => 0,
    }
}

/// Advance `at` past a valid UTF-8 character it splits; invalid bytes keep `at`.
fn skip_split_utf8(bytes: &[u8], at: usize) -> usize {
    for back in 1..=3 {
        let Some(start) = at.checked_sub(back) else {
            break;
        };
        let width = utf8_width(bytes[start]);
        if width <= back {
            continue;
        }
        let end = start + width;
        if end <= bytes.len() && std::str::from_utf8(&bytes[start..end]).is_ok() {
            return end;
        }
    }
    at
}

/// Step back at most 3 bytes from `cap` so a UTF-8 character is not split.
/// Invalid bytes keep the cut at `cap`.
fn utf8_cut_before(bytes: &[u8], cap: usize) -> usize {
    if cap == 0 || cap > bytes.len() {
        return cap;
    }
    // Only a continuation byte after the cut (or the buffer ending right here) can mean
    // the cut landed inside a UTF-8 character.
    if cap < bytes.len() && bytes[cap] & 0b1100_0000 != 0b1000_0000 {
        return cap;
    }
    for back in 1..=3 {
        let Some(start) = cap.checked_sub(back) else {
            break;
        };
        let width = utf8_width(bytes[start]);
        if width <= back {
            continue;
        }
        let end = start + width;
        if end <= bytes.len() {
            if std::str::from_utf8(&bytes[start..end]).is_ok() {
                return start;
            }
        } else if matches!(
            std::str::from_utf8(&bytes[start..]),
            Err(e) if e.valid_up_to() == 0 && e.error_len().is_none()
        ) {
            return start;
        }
    }
    cap
}

fn line_cost(len: usize) -> usize {
    len.saturating_add(LINE_OVERHEAD)
}

fn line_text(raw: &[u8]) -> String {
    let mut raw = raw;
    if raw.last() == Some(&b'\n') {
        raw = &raw[..raw.len() - 1];
    }
    if raw.last() == Some(&b'\r') {
        raw = &raw[..raw.len() - 1];
    }
    String::from_utf8_lossy(raw).into_owned()
}

fn read_stdout_lines(mut pipe: impl Read, bus: &LineBus) {
    let mut buf = Vec::new();
    // How far `buf` has already been searched for a newline. Each read is 8 KiB; searching
    // from the start again would walk a long line on every read.
    let mut scanned = 0usize;
    let mut tmp = [0u8; 8192];
    loop {
        // Park the unfinished line before blocking, so the caller can take it if this read
        // never returns (a grandchild still holds the pipe).
        if !bus.park_partial(&buf) {
            return;
        }
        match pipe.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                if !bus.consume_chunk(&mut buf, &mut scanned, &tmp[..n]) {
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    bus.finish_partial(&mut buf);
}

#[cfg(test)]
fn flush_ready(buf: &mut Vec<u8>, bus: &LineBus, scanned: &mut usize) -> bool {
    let mut guard = lock_bus(&bus.lock);
    if guard.done {
        // Closed before this line could be queued. Park the whole buffer: draining
        // first and then failing `push` used to drop the line and keep only the tail.
        guard.tail.clone_from(buf);
        guard.tail_live = true;
        return false;
    }
    bus.split_locked(guard, buf, scanned)
}

/// Lines the stdout thread has split, capped so a fast child cannot queue without bound.
/// The caller is woken when a line arrives, which is what keeps delivery inside the poll interval.
///
/// The queue, the staged line and the parked tail share `lock`, so a line leaves the tail
/// and enters the queue in one step. A full queue waits on `cv` with the mutex released;
/// [`LineBus::close_and_take`] sets `done` and wakes that wait, and never waits for the
/// reader, so the two cannot deadlock.
struct LineBus {
    lock: Mutex<LineState>,
    cv: Condvar,
}

struct LineState {
    lines: VecDeque<Vec<u8>>,
    bytes: usize,
    done: bool,
    /// Split off but not queued yet. Held here while the queue is full, and when the bus
    /// closes before the push lands, so the line is not dropped and not also left in `tail`.
    staged: Option<Vec<u8>>,
    /// Bytes not yet split into a line.
    tail: Vec<u8>,
    /// `tail` was published by the reader and has not been taken.
    tail_live: bool,
}

struct Taken {
    lines: VecDeque<Vec<u8>>,
    staged: Option<Vec<u8>>,
    tail: Vec<u8>,
}

enum Popped {
    Line(Vec<u8>),
    Empty,
    Done,
}

impl LineBus {
    fn new() -> Self {
        Self {
            lock: Mutex::new(LineState {
                lines: VecDeque::new(),
                bytes: 0,
                done: false,
                staged: None,
                tail: Vec::new(),
                tail_live: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// `false` when the bus is already closed: the partial was taken, so it must not be parked again.
    fn park_partial(&self, buf: &[u8]) -> bool {
        let mut guard = lock_bus(&self.lock);
        if guard.done {
            return false;
        }
        guard.tail.clear();
        guard.tail.extend_from_slice(buf);
        guard.tail_live = true;
        true
    }

    /// Append one read and split off complete lines. `false` when the bus is closed: the new
    /// bytes are parked, and a prefix already taken is not written again.
    fn consume_chunk(&self, buf: &mut Vec<u8>, scanned: &mut usize, chunk: &[u8]) -> bool {
        let mut guard = lock_bus(&self.lock);
        if guard.done {
            // `close_and_take` clears `tail_live` when it copies the tail. Only this
            // chunk is new then. A tail that is still live has not been delivered.
            if !guard.tail_live {
                guard.tail.clear();
            }
            guard.tail.extend_from_slice(chunk);
            guard.tail_live = true;
            return false;
        }
        buf.extend_from_slice(chunk);
        self.split_locked(guard, buf, scanned)
    }

    /// Queue a partial line that had no newline, or leave it if the bus just closed.
    fn finish_partial(&self, buf: &mut Vec<u8>) {
        let mut guard = lock_bus(&self.lock);
        if guard.done {
            // The parked copy was taken with `done`. Queuing `buf` would deliver it twice.
            return;
        }
        if buf.is_empty() {
            guard.tail.clear();
            guard.tail_live = false;
            return;
        }
        let line = std::mem::take(buf);
        let line_len = line_cost(line.len());
        guard.tail.clear();
        guard.tail_live = false;
        guard.staged = Some(line);
        while !guard.done && guard.bytes > 0 && guard.bytes.saturating_add(line_len) > STDOUT_CAP {
            guard = match self.cv.wait(guard) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        if guard.done {
            return;
        }
        if let Some(line) = guard.staged.take() {
            guard.bytes = guard.bytes.saturating_add(line_cost(line.len()));
            guard.lines.push_back(line);
            self.cv.notify_all();
        }
    }

    /// `*scanned` is a prefix of `buf` with no newline in it. This holds the lock the whole
    /// time, so the tail is copied only when the lock is about to be released (the queue is
    /// full, or the chunk is split). Copying the remainder on every `y\n` would fall behind
    /// a flood, and abandon would be able to see that copy beside the queued line.
    fn split_locked(
        &self,
        mut guard: std::sync::MutexGuard<'_, LineState>,
        buf: &mut Vec<u8>,
        scanned: &mut usize,
    ) -> bool {
        let mut queued = false;
        loop {
            if *scanned > buf.len() {
                // A stale cursor would panic on the slice, or skip a newline. Search from the start.
                *scanned = 0;
            }
            let from = *scanned;
            let line = if let Some(rel) = buf[from..].iter().position(|&b| b == b'\n') {
                let i = from + rel;
                if i >= LINE_CAP {
                    let cut = utf8_cut_before(buf, LINE_CAP);
                    let line = buf.drain(..cut).collect::<Vec<_>>();
                    // The newline is still there. Bytes now in front of it have none.
                    *scanned = i - cut;
                    line
                } else {
                    let line = buf.drain(..=i).collect::<Vec<_>>();
                    // Dropped through the newline. What remains has not been searched.
                    *scanned = 0;
                    line
                }
            } else {
                *scanned = buf.len();
                if buf.len() < LINE_CAP {
                    guard.tail.clone_from(buf);
                    guard.tail_live = true;
                    if queued {
                        self.cv.notify_all();
                    }
                    return true;
                }
                let cut = utf8_cut_before(buf, LINE_CAP);
                let line = buf.drain(..cut).collect::<Vec<_>>();
                // The remainder was inside the searched span, so it still has no newline.
                *scanned = buf.len();
                line
            };
            let line_len = line_cost(line.len());
            // `bytes == 0` lets one oversized line through. Anything more waits.
            let must_wait = guard.bytes > 0 && guard.bytes.saturating_add(line_len) > STDOUT_CAP;
            let ready = if must_wait {
                // Remainder and the unqueued line move together, before the wait releases
                // the lock. Abandon then cannot take the old prefix as well as this line.
                guard.tail.clone_from(buf);
                guard.tail_live = true;
                guard.staged = Some(line);
                self.cv.notify_all();
                while !guard.done
                    && guard.bytes > 0
                    && guard.bytes.saturating_add(line_len) > STDOUT_CAP
                {
                    guard = match self.cv.wait(guard) {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                }
                if guard.done {
                    // `staged` still holds the line unless abandon already took it.
                    return false;
                }
                guard.staged.take()
            } else {
                Some(line)
            };
            // Abandon took it while the queue was full.
            let Some(line) = ready else {
                return false;
            };
            guard.bytes = guard.bytes.saturating_add(line_cost(line.len()));
            guard.lines.push_back(line);
            queued = true;
        }
    }

    #[cfg(test)]
    fn push(&self, line: Vec<u8>) -> bool {
        let mut guard = lock_bus(&self.lock);
        if guard.done {
            if guard.tail_live {
                guard.tail.extend_from_slice(&line);
            } else {
                guard.tail = line;
                guard.tail_live = true;
            }
            return false;
        }
        let line_len = line_cost(line.len());
        guard.staged = Some(line);
        while !guard.done && guard.bytes > 0 && guard.bytes.saturating_add(line_len) > STDOUT_CAP {
            guard = match self.cv.wait(guard) {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
        }
        if guard.done {
            return false;
        }
        let Some(line) = guard.staged.take() else {
            return false;
        };
        guard.bytes = guard.bytes.saturating_add(line_cost(line.len()));
        guard.lines.push_back(line);
        self.cv.notify_all();
        true
    }

    /// The reader is blocked in [`Self::push`] with a line staged. Tests use this to wait
    /// until a full queue is actually waiting, without sleeping a fixed time.
    #[cfg(test)]
    fn line_is_staged(&self) -> bool {
        lock_bus(&self.lock).staged.is_some()
    }

    /// Set `done`, wake a reader blocked on a full queue, and take a consistent snapshot.
    /// Oldest lines past [`ABANDON_KEEP`] are dropped here: `on_line` is not called for them.
    fn close_and_take(&self) -> Taken {
        let mut guard = lock_bus(&self.lock);
        guard.done = true;
        let lines = take_newest(&mut guard.lines, ABANDON_KEEP);
        guard.bytes = 0;
        let staged = guard.staged.take();
        let tail = take_tail(&mut guard);
        self.cv.notify_all();
        Taken {
            lines,
            staged,
            tail,
        }
    }

    /// Bytes published after [`Self::close_and_take`], once the reader has noticed `done`.
    fn take_leftover(&self) -> Taken {
        let mut guard = lock_bus(&self.lock);
        let lines = std::mem::take(&mut guard.lines);
        guard.bytes = 0;
        let staged = guard.staged.take();
        let tail = take_tail(&mut guard);
        Taken {
            lines,
            staged,
            tail,
        }
    }

    fn pop(&self, wait: Option<Duration>) -> Popped {
        let mut guard = lock_bus(&self.lock);
        let deadline = wait.map(|w| Instant::now() + w);
        loop {
            if let Some(line) = guard.lines.pop_front() {
                guard.bytes = guard.bytes.saturating_sub(line_cost(line.len()));
                self.cv.notify_all();
                return Popped::Line(line);
            }
            if guard.done {
                return Popped::Done;
            }
            let Some(end) = deadline else {
                return Popped::Empty;
            };
            let now = Instant::now();
            if now >= end {
                return Popped::Empty;
            }
            let waited = self
                .cv
                .wait_timeout(guard, end.saturating_duration_since(now));
            let (next, status) = match waited {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = next;
            if status.timed_out() && guard.lines.is_empty() {
                return if guard.done {
                    Popped::Done
                } else {
                    Popped::Empty
                };
            }
        }
    }

    fn close(&self) {
        let mut guard = lock_bus(&self.lock);
        guard.done = true;
        self.cv.notify_all();
    }
}

fn take_tail(guard: &mut LineState) -> Vec<u8> {
    if !guard.tail_live {
        return Vec::new();
    }
    guard.tail_live = false;
    std::mem::take(&mut guard.tail)
}

/// Keep the newest `keep` lines, in their original order. The rest are dropped.
fn take_newest(lines: &mut VecDeque<Vec<u8>>, keep: usize) -> VecDeque<Vec<u8>> {
    if lines.len() <= keep {
        return std::mem::take(lines);
    }
    let mut kept = Vec::with_capacity(keep);
    for _ in 0..keep {
        if let Some(line) = lines.pop_back() {
            kept.push(line);
        }
    }
    lines.clear();
    kept.reverse();
    VecDeque::from(kept)
}

fn lock_bus(mutex: &Mutex<LineState>) -> std::sync::MutexGuard<'_, LineState> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    run_limited(git_command(dir, args), Duration::from_secs(60), None)
        .map(|o| o.output())
        .unwrap_or_default()
}

/// How long `git add` and `git commit` of a checkpoint may take each.
const COMMIT_LIMIT: Duration = Duration::from_secs(300);

/// `--sparse` for `git add`, only in a sparse checkout: git before 2.34 does not know it.
pub fn sparse_flag(dir: &Path) -> Option<&'static str> {
    let on = git(dir, &["config", "--type=bool", "core.sparseCheckout"]);
    (on.trim() == "true" && knows_sparse_add(&git(dir, &["version"]))).then_some("--sparse")
}

/// Whether `git version` output names 2.34 or newer.
fn knows_sparse_add(version: &str) -> bool {
    let number = version
        .trim()
        .strip_prefix("git version ")
        .unwrap_or_default();
    let mut parts = number.split(['.', ' ']).map(|p| p.parse::<u32>().ok());
    matches!(
        (parts.next().flatten(), parts.next().flatten()),
        (Some(major), Some(minor)) if (major, minor) >= (2, 34)
    )
}

/// Like [`git`], but a failure is an error carrying what git said, on one line. `sub` names the
/// subcommand when it did not finish within `limit`; its index lock is then removed.
fn git_or_why(dir: &Path, sub: &str, args: &[&str], limit: Duration) -> Result<(), String> {
    match run_limited(git_command(dir, args), limit, None) {
        Ok(o) if o.timed_out => {
            remove_index_lock(dir);
            Err(format!(
                "git {sub} did not finish within {} s",
                limit.as_secs()
            ))
        }
        Ok(o) if o.exit == Some(0) => Ok(()),
        Ok(o) => Err(tail(o.output().trim(), 300).replace('\n', "; ")),
        Err(e) => Err(e.to_string()),
    }
}

/// Remove the index lock a killed git left in the linked worktree `dir`. Never the lock of a main
/// checkout (there `.git` is a directory).
fn remove_index_lock(dir: &Path) {
    if !dir.join(".git").is_file() {
        return;
    }
    if let Some(path) = git_checked(dir, &["rev-parse", "--git-path", "index.lock"]) {
        let _ = std::fs::remove_file(dir.join(path.trim()));
    }
}

/// Where `core.ignorecase` is on, mark every tracked path that has a twin differing only in
/// case `--assume-unchanged` in the index of `dir`, and return those paths. One file stands for
/// the twins there, so otherwise a reset changes which one git reports as modified, and a commit
/// writes one's content over the other.
fn assume_unchanged_case_twins(dir: &Path) -> Vec<String> {
    let on = git(dir, &["config", "--type=bool", "core.ignorecase"]);
    if on.trim() != "true" {
        return Vec::new();
    }
    let tracked = git_checked(dir, &["ls-files", "-z"]).unwrap_or_default();
    let mut groups = std::collections::BTreeMap::<String, Vec<&str>>::new();
    for path in tracked.split('\0').filter(|p| !p.is_empty()) {
        groups.entry(path.to_lowercase()).or_default().push(path);
    }
    let twins: Vec<&str> = groups
        .into_values()
        .filter(|g| g.len() > 1)
        .flatten()
        .collect();
    if twins.is_empty() {
        return Vec::new();
    }
    let mut c = git_program();
    c.current_dir(dir)
        .args(["update-index", "--assume-unchanged", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let marked = c.spawn().and_then(|mut child| {
        let input: String = twins.iter().map(|p| format!("{p}\0")).collect();
        let written = child
            .stdin
            .take()
            .map(|mut pipe| std::io::Write::write_all(&mut pipe, input.as_bytes()));
        let status = child.wait()?;
        written.transpose().map(|_| status.success())
    });
    if !marked.unwrap_or(false) {
        return Vec::new();
    }
    twins.into_iter().map(str::to_string).collect()
}

fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut c = git_program();
    c.current_dir(dir)
        .stdin(Stdio::null())
        .args([
            "-c",
            "user.name=pipishrimp-relay",
            "-c",
            "user.email=relay@localhost",
        ])
        .args(args);
    c
}

static WORKTREES_IN_TEMP: AtomicBool = AtomicBool::new(false);

/// For tests outside this crate: keep worktrees in the temp directory, not under the real home.
#[doc(hidden)]
pub fn keep_worktrees_in_temp() {
    WORKTREES_IN_TEMP.store(true, Ordering::SeqCst);
}

/// Where the worktree of a run in `repo` goes. This crate's unit tests use the temp directory.
fn worktree_parent(repo: &Path) -> PathBuf {
    if cfg!(test) || WORKTREES_IN_TEMP.load(Ordering::SeqCst) {
        return std::env::temp_dir();
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    lasting_parent(std::env::var_os("PIPI_SHRIMP_DATA_DIR"), home, repo)
        .unwrap_or_else(std::env::temp_dir)
}

/// Where worktrees are made, for `relay-clean` to look for those it has no record of.
pub fn worktree_place() -> PathBuf {
    if cfg!(test) || WORKTREES_IN_TEMP.load(Ordering::SeqCst) {
        return std::env::temp_dir();
    }
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match (
        lasting_place(std::env::var_os("PIPI_SHRIMP_DATA_DIR"), home),
        std::env::current_dir(),
    ) {
        (Some(place), Ok(here)) => here.join(place),
        _ => std::env::temp_dir(),
    }
}

fn lasting_place(data_dir: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let set = |v: Option<OsString>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
    // No hidden directory: some tools refuse a path with a dot in it (Express 5 answers 404).
    Some(match set(data_dir) {
        Some(dir) => dir.join("relay-worktrees"),
        None => set(home)?.join("pipishrimp-relay-worktrees"),
    })
}

/// A directory the system does not clean up (macOS and Linux delete old files in the temp
/// directory), made if needed. `None` without one, when it cannot be made, or when it would lie
/// inside `repo`.
fn lasting_parent(
    data_dir: Option<OsString>,
    home: Option<OsString>,
    repo: &Path,
) -> Option<PathBuf> {
    let place = lasting_place(data_dir, home)?;
    // Git runs in the repository: a relative path would be read from there.
    let parent = std::env::current_dir().ok()?.join(place);
    // Links resolved as far as the path exists, so it can be compared before it is made.
    let real = |p: &Path| {
        p.ancestors()
            .find_map(|a| Some(a.canonicalize().ok()?.join(p.strip_prefix(a).ok()?)))
            .unwrap_or_else(|| p.to_path_buf())
    };
    if real(&parent).starts_with(real(repo)) {
        return None;
    }
    std::fs::create_dir_all(&parent).ok()?;
    #[cfg(unix)]
    std::fs::set_permissions(&parent, std::os::unix::fs::PermissionsExt::from_mode(0o700)).ok()?;
    Some(parent)
}

/// A checkout of the user's last commit on a new branch, outside the user's checkout: where an
/// external agent may edit files without touching it.
pub struct Worktree {
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
    /// Commit this worktree started on (equals `base` for a fresh run; the old branch tip or
    /// carry-over commit for a resumed run).
    pub start: String,
    /// Uncommitted changes in the user's checkout when it was made: the agent cannot see them.
    pub user_uncommitted: usize,
    /// Made from a bare repository: there is no checkout there to merge into.
    pub bare: bool,
    /// Tracked paths that differ only in case, where `core.ignorecase` is on: this disk holds
    /// only one of each group. git is told not to look at them (`--assume-unchanged`).
    pub unseen_case: Vec<String>,
    /// When it was made (Unix seconds): commits older than this are not the agent's.
    pub created: u64,
    /// Refs made to keep commits that would otherwise be lost (see [`Worktree::keep`]).
    pub kept: std::sync::Mutex<Vec<String>>,
    /// Our own bookkeeping commits (see [`Worktree::checkpoint`]), by sha: the user's git
    /// config may give them any author, so they are known by what we made, not by who.
    pub checkpoints: std::sync::Mutex<Vec<String>>,
    /// Our commit of what checkout left modified (see [`Worktree::commit_checkout_changes`]).
    pub own_commit: std::sync::Mutex<Option<String>>,
    /// The last [`Worktree::settle`] removed files that only a left-aside branch ignored.
    pub cleaned_ignored: AtomicBool,
    /// Symlinks relay made in this worktree (`--link`), never removed by restores.
    links: std::sync::Mutex<Vec<String>>,
}

/// Where the agent's work ended up, as checked after it stopped.
#[derive(Debug, Clone, PartialEq)]
pub enum Settled {
    /// On our branch (committed by it or by our checkpoint).
    Ours,
    /// It committed on a branch it made (named), or a detached commit; our branch now holds it.
    Adopted(String),
    /// It switched the worktree to an existing branch of the user's: nothing was committed there.
    UserBranch(String),
    /// It left HEAD on a commit that does not come from where it started: nothing was taken.
    Unrelated,
    /// Our commit of what it left failed: its edits are uncommitted. Holds what git said,
    /// which may be nothing (see [`commit_failure`]).
    CommitFailed(String),
    /// It committed on this branch of its own (or, detached, on what is kept as this ref), which
    /// does not build on the work our branch already holds: ours is left as it was.
    LeftAside(String),
}

/// Why a [`Settled::CommitFailed`] happened, for a message.
pub fn commit_failure(why: &str) -> String {
    if why.is_empty() {
        "a hook or setting refused the commit".to_string()
    } else if (why.starts_with("git ") && why.contains(" did not finish within "))
        || why.ends_with(" are still being written")
    {
        why.to_string()
    } else {
        format!("git said: {why}")
    }
}

fn still_being_written(lines: &[String]) -> String {
    let files: Vec<&str> = lines
        .iter()
        .take(3)
        .map(|l| l.get(3..).unwrap_or(l.as_str()).trim())
        .collect();
    format!("{} are still being written", files.join(", "))
}

fn finish_dirty_commit(
    mut left: Vec<String>,
    deadline: Duration,
    step: Duration,
    mut check: impl FnMut() -> Vec<String>,
    mut commit: impl FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let start = Instant::now();
    while !left.is_empty() && start.elapsed() < deadline {
        std::thread::sleep(step.min(deadline.saturating_sub(start.elapsed())));
        left = check();
    }
    if left.is_empty() {
        return Ok(());
    }
    commit()?;
    let left = check();
    if left.is_empty() {
        Ok(())
    } else {
        Err(still_being_written(&left))
    }
}

fn clean_exclude_pattern(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('/');
    for c in name.trim_end_matches('/').chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn checkout_destinations(reflog: &str) -> std::collections::HashSet<&str> {
    reflog
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("checkout: moving from ")?
                .split_once(" to ")
                .map(|(_, dest)| dest)
        })
        .collect()
}

fn worktree_repo_dir(dir: &Path) -> Result<(String, bool), String> {
    let top = git_checked(dir, &["rev-parse", "--show-toplevel"])
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if !top.is_empty() {
        return Ok((top, false));
    }
    let is_bare = git_checked(dir, &["rev-parse", "--is-bare-repository"])
        .is_some_and(|s| s.trim() == "true");
    if is_bare {
        if let Some(common) = git_checked(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        {
            return Ok((common, true));
        }
    }
    Err(format!(
        "{} is not in a git repository (other agents work in a git worktree, so relay needs one)",
        dir.display()
    ))
}

fn no_commit_error(dir: &Path) -> String {
    format!(
        "the repository in {} has no commit yet; commit the files first (other agents start from the last commit)",
        dir.display()
    )
}

impl Worktree {
    pub fn create(dir: &Path) -> Result<Worktree, String> {
        Self::create_with_cancel(dir, None)
    }

    pub fn create_with_cancel(dir: &Path, cancel: Option<&AtomicBool>) -> Result<Worktree, String> {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Err("could not create a worktree: cancelled".to_string());
        }
        let _ = worktree_repo_dir(dir)?;
        let base = git(dir, &["rev-parse", "HEAD"]).trim().to_string();
        if base.is_empty() || !base.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(no_commit_error(dir));
        }
        Self::create_from_with_cancel(dir, &base, &base, cancel)
    }

    /// Create a worktree on a new branch `relay/<id>` starting at commit `start`, while keeping
    /// `base` as the diff base for reviews and change detection.
    pub fn create_from_with_cancel(
        dir: &Path,
        start: &str,
        base: &str,
        cancel: Option<&AtomicBool>,
    ) -> Result<Worktree, String> {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Err("could not create a worktree: cancelled".to_string());
        }
        let (repo_dir, is_bare) = worktree_repo_dir(dir)?;
        let is_hex = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_hexdigit());
        if !is_hex(start) || !is_hex(base) {
            return Err(no_commit_error(dir));
        }
        let repo = PathBuf::from(repo_dir);
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut tries = 0u64;
        let (branch, path) = loop {
            let unique = format!(
                "{stamp}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            let branch = format!("relay/{unique}");
            let parent = worktree_parent(&repo);
            let path = parent.join(format!("pipishrimp-relay-{unique}"));
            // The temp directory is shared: ours is closed to others before anything is in it.
            #[cfg(unix)]
            if parent == std::env::temp_dir() {
                std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
                    .create(&path)
                    .map_err(|e| format!("could not create a worktree: {}: {e}", path.display()))?;
            }
            let mut add = git_program();
            add.current_dir(&repo).stdin(Stdio::null()).args([
                "worktree",
                "add",
                "-q",
                "-b",
                &branch,
                &path.to_string_lossy(),
                start,
            ]);
            // The checkout can fail or be stopped at the limit after the directory exists (a slow
            // LFS smudge, a failing post-checkout hook): then it is half checked out. Clean up.
            let made = run_limited(add, Duration::from_secs(300), cancel);
            let cancelled = made.as_ref().is_ok_and(|o| o.cancelled)
                || cancel.is_some_and(|c| c.load(Ordering::SeqCst));
            let ok = made
                .as_ref()
                .is_ok_and(|o| o.exit == Some(0) && !o.timed_out && !o.stalled && !cancelled);
            // Git commands run here must be on our branch: anything else would act on the user's.
            let elsewhere = (ok && path.exists())
                .then(|| git_checked(&path, &["rev-parse", "--abbrev-ref", "HEAD"]))
                .map(|head| head.unwrap_or_default().trim().to_string())
                .filter(|head| *head != branch);
            if !ok || !path.exists() || elsewhere.is_some() {
                // A killed `worktree add` leaves its entry locked ("initializing"): unlock, and force
                // twice (removes locked ones), before the branch can go.
                git(&repo, &["worktree", "unlock", &path.to_string_lossy()]);
                git(
                    &repo,
                    &[
                        "worktree",
                        "remove",
                        "--force",
                        "--force",
                        &path.to_string_lossy(),
                    ],
                );
                let _ = std::fs::remove_dir_all(&path);
                // Only this registration: a prune would also drop the user's own worktrees whose
                // disk is not mounted.
                git(
                    &repo,
                    &[
                        "worktree",
                        "remove",
                        "--force",
                        "--force",
                        &path.to_string_lossy(),
                    ],
                );
                git(&repo, &["branch", "-D", &branch]);
                // `branch -D` reads every worktree and fails with one that cannot be read; this
                // does not. The branch name is this try's alone.
                git(
                    &repo,
                    &["update-ref", "-d", &format!("refs/heads/{branch}")],
                );
                let made_timed_out = made.as_ref().is_ok_and(|o| o.timed_out);
                let why = if let Some(head) = elsewhere {
                    format!(
                        "the new worktree is on `{head}`, not on {branch} (a post-checkout hook?)"
                    )
                } else if cancelled {
                    "cancelled".to_string()
                } else {
                    match made {
                        Ok(o) if o.timed_out => {
                            "the checkout took longer than 5 minutes".to_string()
                        }
                        Ok(o) => o.output().trim().to_string(),
                        Err(e) => e.to_string(),
                    }
                };
                // Another `worktree add` in this repository, still half made: try again.
                if tries < 3
                    && why.contains("failed to read")
                    && why.contains("worktrees/")
                    && !cancelled
                    && !made_timed_out
                {
                    tries += 1;
                    let apart = u64::from(std::process::id() % 97);
                    std::thread::sleep(Duration::from_millis(tries * (50 + apart)));
                    continue;
                }
                return Err(format!("could not create a worktree: {why}"));
            }
            break (branch, path);
        };
        // A bare repository has no files of its own to be uncommitted.
        let user_uncommitted =
            git_checked(&repo, &["--no-optional-locks", "status", "--porcelain"])
                .filter(|_| !is_bare)
                .map_or(0, |status| status.lines().count());
        let mut wt = Worktree {
            repo,
            path,
            branch,
            base: base.to_string(),
            start: start.to_string(),
            user_uncommitted,
            bare: is_bare,
            unseen_case: Vec::new(),
            created: stamp,
            kept: std::sync::Mutex::new(Vec::new()),
            checkpoints: std::sync::Mutex::new(Vec::new()),
            own_commit: std::sync::Mutex::new(None),
            cleaned_ignored: AtomicBool::new(false),
            links: std::sync::Mutex::new(Vec::new()),
        };
        // A resumed run: in a sparse checkout, what earlier stages committed outside the cone
        // is not on disk yet.
        if wt.start != wt.base {
            wt.check_out_committed_outside_cone();
        }
        wt.unseen_case = assume_unchanged_case_twins(&wt.path);
        Ok(wt)
    }

    /// Where in this worktree a command started from `dir` belongs: the same subdirectory of the
    /// repository. Also returns that subdirectory ("" at the top) and whether it is missing here
    /// (not committed yet), in which case the directory is the top of the worktree.
    pub fn work_dir_for(&self, dir: &Path) -> (PathBuf, String, bool) {
        let prefix = git(dir, &["rev-parse", "--show-prefix"]).trim().to_string();
        if !prefix.is_empty() && self.path.join(&prefix).is_dir() {
            (self.path.join(&prefix), prefix, false)
        } else {
            let missing = !prefix.is_empty();
            (self.path.clone(), prefix, missing)
        }
    }

    /// Commit whatever the agent left where it is, so each stage's changes are one commit. Hooks
    /// and signing are the user's settings for their own commits, not for this bookkeeping one.
    /// `--no-verify` alone still runs `prepare-commit-msg`, hence the hooks path with no hooks.
    pub fn checkpoint(&self, label: &str) -> Result<(), String> {
        self.commit(label, "-A")
    }

    /// Commit what git reports as modified in tracked files right after checkout. Untracked
    /// files (a hook may have made them) are left out. The commit is remembered as ours: a
    /// branch holding only it holds no work.
    pub fn commit_checkout_changes(&self, label: &str) -> Result<(), String> {
        self.commit(label, "-u")?;
        let head = git(&self.path, &["rev-parse", "HEAD"]).trim().to_string();
        *self.own_commit.lock().unwrap() = Some(head);
        Ok(())
    }

    fn commit(&self, label: &str, what: &str) -> Result<(), String> {
        let before = git(&self.path, &["rev-parse", "HEAD"]).trim().to_string();
        // In a sparse checkout the agent may write outside the cone, which a plain add refuses.
        // Files that are only absent there are not recorded as deleted.
        let mut add = vec!["add", what];
        add.extend(sparse_flag(&self.path));
        git_or_why(&self.path, "add", &add, COMMIT_LIMIT)?;
        // No commit for nothing: an empty one would move `HEAD~1` off the last work. A merge
        // in progress is committed even when its files equal HEAD's.
        let unchanged = git_checked(
            &self.path,
            &["diff", "--cached", "--quiet", "--ignore-submodules=none"],
        );
        let merging = git_checked(&self.path, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]);
        if unchanged.is_some() && merging.is_none() {
            return Ok(());
        }
        let committed = git_or_why(
            &self.path,
            "commit",
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--no-verify",
                "-q",
                "-m",
                label,
            ],
            COMMIT_LIMIT,
        );
        let after = git(&self.path, &["rev-parse", "HEAD"]).trim().to_string();
        if !after.is_empty() && after != before {
            self.checkpoints.lock().unwrap().push(after);
        }
        committed
    }

    /// Uncommitted entries, without what is only dirty inside a submodule or nested repository:
    /// no commit here can take that.
    fn uncommitted_lines(&self) -> Vec<String> {
        git(
            &self.path,
            &[
                "status",
                "--porcelain",
                "--untracked-files=normal",
                "--ignore-submodules=dirty",
            ],
        )
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect()
    }

    /// `git status --porcelain` lines of the worktree (none when git fails).
    pub fn status_lines(&self) -> Vec<String> {
        git_checked(
            &self.path,
            &["status", "--porcelain", "--untracked-files=normal"],
        )
        .map(|o| o.lines().map(str::to_string).collect())
        .unwrap_or_default()
    }

    /// Submodules and nested repositories with edits of their own, after a [`Worktree::settle`].
    pub fn nested_changes(&self) -> Vec<String> {
        self.status_lines()
            .iter()
            .filter_map(|l| l.get(3..).map(str::to_string))
            .collect()
    }

    /// Record a symlink relay made in this worktree (`--link`), so restores never remove it.
    pub fn record_link(&self, name: &str) {
        let name = name.trim_end_matches('/');
        if !name.is_empty() {
            self.links.lock().unwrap().push(name.to_string());
        }
    }

    /// Whether `path` (from `git status` or `ls-files`) is one of the links relay made, or inside it.
    pub fn is_link(&self, path: &str) -> bool {
        let links = self.links.lock().unwrap();
        let path = path.trim_end_matches('/');
        links.iter().any(|link| {
            path == link
                || path
                    .strip_prefix(link.as_str())
                    .is_some_and(|r| r.starts_with('/'))
        })
    }

    fn clean_with_links(&self, flags: &str, path: Option<&str>) {
        let links = self.links.lock().unwrap().clone();
        let patterns: Vec<String> = links.iter().map(|n| clean_exclude_pattern(n)).collect();
        let mut args: Vec<&str> = Vec::new();
        if path.is_some() {
            args.push("--literal-pathspecs");
        }
        args.push("clean");
        args.push(flags);
        for p in &patterns {
            args.push("-e");
            args.push(p.as_str());
        }
        if let Some(p) = path {
            args.push("--");
            args.push(p);
        }
        git(&self.path, &args);
    }

    /// Undo what a command changed since the last commit. Ignored files (build output, links),
    /// submodules and nested repositories are left alone.
    pub fn restore(&self) {
        git(
            &self.path,
            &["reset", "-q", "--hard", "--no-recurse-submodules"],
        );
        self.check_out_committed_outside_cone();
        self.clean_with_links("-fdq", None);
    }

    /// In a sparse checkout a hard reset removes a file outside the cone that a stage committed:
    /// check those out again, for the next agent and the check.
    fn check_out_committed_outside_cone(&self) {
        if sparse_flag(&self.path).is_none() {
            return;
        }
        let list = |args: &[&str]| git_checked(&self.path, args).unwrap_or_default();
        let changed = list(&["diff", "--name-only", "-z", &self.base, "HEAD"]);
        let changed: std::collections::HashSet<&str> = changed.split('\0').collect();
        let entries = list(&["ls-files", "-t", "-z"]);
        let skipped: Vec<&str> = entries
            .split('\0')
            .filter_map(|e| e.strip_prefix("S "))
            .filter(|p| changed.contains(p))
            .collect();
        // In parts: the command line has a length limit.
        for paths in skipped.chunks(100) {
            let mut args = vec![
                "--literal-pathspecs",
                "checkout",
                "-q",
                "--ignore-skip-worktree-bits",
                "HEAD",
                "--",
            ];
            args.extend(paths);
            git(&self.path, &args);
        }
    }

    /// Like [`Worktree::restore`], nested git repositories included: for a tree where everything
    /// untracked is known to be what a command made.
    pub fn restore_all(&self) {
        self.restore();
        self.clean_with_links("-ffdq", None);
    }

    /// Untracked paths git does not ignore, unquoted; a directory or nested repository is one.
    pub fn untracked_paths(&self) -> Vec<String> {
        git_checked(
            &self.path,
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "--directory",
                "-z",
            ],
        )
        .map(|o| {
            o.split('\0')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
    }

    /// [`Worktree::restore`] after a check, also removing the nested repositories it made:
    /// those not among `before`, the [`Worktree::untracked_paths`] from before it ran.
    pub fn restore_after_check(&self, before: &[String]) {
        self.restore();
        for path in self.untracked_paths() {
            if !before.contains(&path) && !self.is_link(&path) {
                self.clean_with_links("-ffdq", Some(&path));
            }
        }
    }

    /// Bring a branch that is behind ours up to it, unless some worktree has it checked out.
    pub fn fast_forward(&self, name: &str) {
        if self.is_ancestor(name, &self.branch) {
            git(&self.path, &["branch", "-f", name, &self.branch]);
        }
    }

    /// After the agent stopped: commit what it left and make our branch hold its work, whatever it
    /// did with branches. `before` = the branch names before it started; `earlier` = those of them
    /// that earlier agents of this run made, each with its tip before this one started; `tip` = our
    /// branch's commit before it started.
    pub fn settle(
        &self,
        before: &[String],
        earlier: &[(String, String)],
        tip: &str,
        label: &str,
    ) -> Settled {
        // The agent is gone; one killed during a commit leaves the lock behind.
        remove_index_lock(&self.path);
        self.cleaned_ignored.store(false, Ordering::SeqCst);
        let mut at = git(&self.path, &["rev-parse", "--abbrev-ref", "HEAD"])
            .trim()
            .to_string();
        if !at.is_empty()
            && at != "HEAD"
            && at != self.branch
            && before.contains(&at)
            && !earlier.iter().any(|(name, _)| *name == at)
        {
            // the user's own branch: never commit on it or report its history as the agent's
            return Settled::UserBranch(at);
        }
        // On a commit our branch already holds (it went back to look at older code), detached or
        // on a branch of its own, and nothing changed there: back to our branch.
        if at != self.branch
            && self.is_ancestor("HEAD", &self.branch)
            && self.uncommitted_lines().is_empty()
        {
            git(&self.path, &["checkout", "-q", &self.branch]);
            at = self.branch.clone();
        }
        // Anything but our branch must hold only the agent's own commits on top of the base: a
        // branch git made from a remote one (`git switch develop`) carries other people's work.
        if at != self.branch && !self.only_new_commits("HEAD") {
            return Settled::Unrelated;
        }
        let committed = self.checkpoint(label);
        let left = self.uncommitted_lines();
        if !left.is_empty() {
            match committed {
                Err(why) => return Settled::CommitFailed(why),
                Ok(()) => {
                    if let Err(why) = finish_dirty_commit(
                        left,
                        Duration::from_secs(2),
                        Duration::from_millis(200),
                        || self.uncommitted_lines(),
                        || self.checkpoint(label),
                    ) {
                        return Settled::CommitFailed(why);
                    }
                }
            }
        }
        if at != self.branch {
            let sha = git(&self.path, &["rev-parse", "HEAD"]).trim().to_string();
            // Our branch has work its HEAD does not build on: moving there would drop it. Unless
            // its branch once held our tip: then it rewrote that work (amend, squash, rebase).
            if !(self.is_ancestor(&self.branch, "HEAD")
                || self.holds_no_work(&self.branch)
                || at != "HEAD" && self.has_held_our_tip(&at))
            {
                let left = if at == "HEAD" { self.keep(&sha) } else { at };
                if let Err(why) = git_or_why(
                    &self.path,
                    "checkout",
                    &["checkout", "-q", &self.branch],
                    COMMIT_LIMIT,
                ) {
                    return Settled::CommitFailed(why);
                }
                // The tree was clean on the branch left: what is untracked now is only what
                // its .gitignore hid, which the next stage must not commit.
                let hidden = self.untracked_paths().len();
                self.clean_with_links("-fdq", None);
                let removed = self.untracked_paths().len() < hidden;
                self.cleaned_ignored.store(removed, Ordering::SeqCst);
                return Settled::LeftAside(left);
            }
            self.move_branch_to(&sha);
            return Settled::Adopted(if at == "HEAD" {
                "(a detached commit)".to_string()
            } else {
                at
            });
        }
        // This agent left our branch's files as it found them (earlier agents may have changed
        // them), or our branch holds no change at all: its work may be on a branch of its own.
        let untouched = self.same_files(tip, "HEAD");
        let empty = self.holds_no_work("HEAD");
        if untouched || empty {
            if let Some(b) = self.branch_it_made(before, earlier, tip) {
                if !empty && !self.is_ancestor(tip, &b) {
                    return Settled::LeftAside(b);
                }
                if untouched {
                    // Or commits that add up to nothing would be kept as work left behind.
                    git(&self.path, &["reset", "-q", "--soft", tip]);
                }
                let sha = git(&self.path, &["rev-parse", &b]).trim().to_string();
                self.move_branch_to(&sha);
                return Settled::Adopted(b);
            }
        }
        Settled::Ours
    }

    /// The reflog of `branch` has the commit our branch is on now.
    fn has_held_our_tip(&self, branch: &str) -> bool {
        let tip = git(&self.path, &["rev-parse", &self.branch]);
        let log = git_checked(
            &self.path,
            &[
                "reflog",
                "show",
                "--format=%H",
                &format!("refs/heads/{branch}"),
            ],
        );
        log.is_some_and(|l| l.lines().any(|sha| sha == tip.trim()))
    }

    /// Both commits hold the same files (`false` when git cannot say).
    fn same_files(&self, a: &str, b: &str) -> bool {
        git_checked(&self.path, &["diff", "--name-only", a, b]).is_some_and(|o| o.trim().is_empty())
    }

    /// `rev` holds the files of the base, or of our own commit on it (see
    /// [`Worktree::commit_checkout_changes`]).
    fn holds_no_work(&self, rev: &str) -> bool {
        // On carried-over work our commit holds that work too.
        let own = self.own_commit.lock().unwrap().clone();
        self.same_files(&self.base, rev)
            || self.start == self.base && own.is_some_and(|own| self.same_files(&own, rev))
    }

    /// Point our branch at `sha` (and check it out), first keeping its old tip when that holds
    /// work `sha` does not contain.
    fn move_branch_to(&self, sha: &str) {
        let old = git(&self.path, &["rev-parse", &self.branch])
            .trim()
            .to_string();
        if !old.is_empty()
            && old != sha
            && !self.is_ancestor(&old, sha)
            && !self.holds_no_work(&old)
        {
            self.keep(&old);
        }
        git(&self.path, &["checkout", "-q", "-B", &self.branch, sha]);
    }

    /// Keep `sha` under `refs/pipishrimp/kept/<run>/<n>` so it survives the worktree.
    fn keep(&self, sha: &str) -> String {
        let mut kept = self.kept.lock().unwrap();
        let run = self.branch.trim_start_matches("relay/");
        let name = format!("refs/pipishrimp/kept/{run}/{}", kept.len() + 1);
        git(&self.path, &["update-ref", &name, sha]);
        kept.push(name.clone());
        name
    }

    /// Commits the agent made that are on none of what is reported (a detached HEAD it left, work
    /// it reset away, earlier versions of an amended commit): never taken as its result, but kept
    /// as refs so nothing it did is lost when the worktree goes. Returns the refs and whether
    /// every such commit is covered by them (checked with git, failing toward `false`): only then
    /// may the worktree be removed.
    pub fn keep_stray_commits(&self) -> (Vec<String>, bool) {
        let tip = git(&self.path, &["rev-parse", &self.branch])
            .trim()
            .to_string();
        // Commits the agent created (its HEAD log): not the ones it only checked out, which are
        // someone else's and safe where they are.
        let Some(log) = git_checked(&self.path, &["reflog", "--format=%H %gs", "HEAD"]) else {
            return (self.kept.lock().unwrap().clone(), false);
        };
        if log.trim().is_empty() {
            // No HEAD log (core.logAllRefUpdates=false): nothing can be verified.
            return (self.kept.lock().unwrap().clone(), false);
        }
        let mut cands: Vec<String> = Vec::new();
        for line in log.lines() {
            let Some((sha, what)) = line.trim().split_once(' ') else {
                continue;
            };
            // A fast-forward or the start of a rebase only moves HEAD to someone else's commit.
            let made = ["commit", "merge", "rebase", "cherry-pick", "revert", "am"]
                .iter()
                .any(|k| what.starts_with(k))
                && !what.ends_with("Fast-forward")
                && !what.contains("(start)");
            if made && !cands.iter().any(|c| c == sha) {
                cands.push(sha.to_string());
            }
        }
        // Commits the reflog reaches that our branch and the kept refs do not.
        let uncovered = |extra: &[String]| -> Option<Vec<String>> {
            // Only the agent's own commits (newer than the worktree): a branch it merely looked at
            // is the user's, safe where it is.
            let mut args: Vec<String> = vec![
                "rev-list".into(),
                format!("--since={}", self.created.saturating_sub(1)),
            ];
            args.extend(cands.iter().cloned());
            args.push("--not".into());
            args.push(tip.clone());
            args.extend(extra.iter().cloned());
            args.extend(self.own_commit.lock().unwrap().clone());
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            git_checked(&self.path, &args)
                .map(|o| o.lines().map(|l| l.trim().to_string()).collect())
        };
        let Some(stray) = uncovered(&[]) else {
            return (self.kept.lock().unwrap().clone(), false);
        };
        let stray: std::collections::HashSet<String> = stray.into_iter().collect();
        // Candidates worth a ref: the agent's own, with changes, not already kept.
        let already: Vec<String> = self
            .kept
            .lock()
            .unwrap()
            .iter()
            .map(|r| git(&self.path, &["rev-parse", r]).trim().to_string())
            .collect();
        let eligible: Vec<String> = cands
            .iter()
            .filter(|c| stray.contains(*c) && !already.contains(c))
            .filter(|c| self.only_new_commits(c) && !self.holds_no_work(c))
            .cloned()
            .collect();
        // Among those, the ones no other contains (amended versions are siblings: all stay).
        let tips: Vec<String> = if eligible.len() > 1 {
            let mut args = vec!["merge-base".to_string(), "--independent".to_string()];
            args.extend(eligible.iter().cloned());
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            match git_checked(&self.path, &args) {
                Some(o) => {
                    let ind: std::collections::HashSet<&str> = o.lines().map(str::trim).collect();
                    eligible
                        .iter()
                        .filter(|c| ind.contains(c.as_str()))
                        .cloned()
                        .collect()
                }
                None => eligible,
            }
        } else {
            eligible
        };
        for t in tips.iter().take(MAX_KEPT) {
            self.keep(t);
        }
        let kept = self.kept.lock().unwrap().clone();
        // Everything the agent left must now be reachable from our branch or a kept ref.
        let covered = uncovered(&kept).is_some_and(|rest| rest.is_empty());
        (kept, covered)
    }

    /// `rev` descends from the base and every commit not already on `start` is newer than this
    /// worktree.
    fn only_new_commits(&self, rev: &str) -> bool {
        if !self.descends_from_base(rev) {
            return false;
        }
        let before = format!("--before={}", self.created.saturating_sub(1));
        if self.start == self.base {
            git(
                &self.path,
                &["rev-list", &format!("{}..{rev}", self.base), &before],
            )
            .trim()
            .is_empty()
        } else {
            git(
                &self.path,
                &["rev-list", &before, rev, "--not", &self.start, &self.base],
            )
            .trim()
            .is_empty()
        }
    }

    fn is_ancestor(&self, a: &str, b: &str) -> bool {
        let mut c = git_program();
        c.current_dir(&self.path)
            .stdin(Stdio::null())
            .args(["merge-base", "--is-ancestor", a, b]);
        run_limited(c, Duration::from_secs(30), None).is_ok_and(|o| o.exit == Some(0))
    }

    /// The branch names of the repository (shared by every worktree), to see which ones a run made.
    pub fn branch_names(&self) -> Vec<String> {
        git(
            &self.path,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
        )
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn descends_from_base(&self, rev: &str) -> bool {
        let mut c = git_program();
        c.current_dir(&self.path).stdin(Stdio::null()).args([
            "merge-base",
            "--is-ancestor",
            &self.base,
            rev,
        ]);
        run_limited(c, Duration::from_secs(30), None).is_ok_and(|o| o.exit == Some(0))
    }

    /// A branch this agent made in this worktree and committed on before switching back to ours:
    /// new since `before` (or an earlier agent's that moved since), checked out here (this worktree's own HEAD log says so, which rules
    /// out branches other workers or the user made meanwhile), descending from where it started
    /// and holding changes that `tip` (our branch before this agent) does not. One that builds on
    /// `tip` comes first, then the newest.
    fn branch_it_made(
        &self,
        before: &[String],
        earlier: &[(String, String)],
        tip: &str,
    ) -> Option<String> {
        let visited = git(&self.path, &["reflog", "show", "--format=%gs", "HEAD"]);
        let destinations = checkout_destinations(&visited);
        self.branch_names()
            .into_iter()
            .filter(|b| *b != self.branch)
            // An earlier agent's branch that stayed put is not this one's work: taking it would
            // undo a revert made on our branch.
            .filter(|b| match earlier.iter().find(|(name, _)| name == b) {
                Some((_, tip)) => git(&self.path, &["rev-parse", b]).trim() != tip,
                None => !before.contains(b),
            })
            .filter(|b| destinations.contains(b.as_str()))
            // Only the agent's own commits on top of the base (not a branch git made from a
            // remote one, which carries other people's work).
            .filter(|b| self.only_new_commits(b))
            .filter(|b| {
                !git(&self.path, &["diff", "--name-only", &self.base, b])
                    .trim()
                    .is_empty()
            })
            // Nothing new when it is behind `tip`, or holds the same files.
            .filter(|b| !self.is_ancestor(b, tip) && !self.same_files(tip, b))
            .max_by_key(|b| {
                let time = git(&self.path, &["log", "-1", "--format=%ct", b])
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(0);
                (self.is_ancestor(tip, b), time)
            })
    }

    /// Files changed since the base commit.
    pub fn changed_files(&self) -> Vec<String> {
        git(&self.path, &["diff", "--name-only", &self.base, "HEAD"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub fn diff_stat(&self) -> String {
        // The default 80 columns cut long paths to `...`, which no agent can open.
        git(
            &self.path,
            &[
                // Names outside ASCII as they are, not as `\346...`.
                "-c",
                "core.quotepath=false",
                "diff",
                "--stat=250,230",
                "--stat-graph-width=10",
                &self.base,
                "HEAD",
            ],
        )
    }

    /// Delete the worktree and its branch (used when the agent changed nothing).
    pub fn discard(&self) {
        git(
            &self.repo,
            &[
                "worktree",
                "remove",
                "--force",
                &self.path.to_string_lossy(),
            ],
        );
        // The branch goes only when it holds nothing but our own bookkeeping commits: commits the
        // agent made that add up to no change (one and its revert) are still its work.
        if !self.branch_has_agent_commits() {
            git(&self.repo, &["branch", "-D", &self.branch]);
        }
    }

    /// Our branch has commits after the base that are not our checkpoints.
    pub fn branch_has_agent_commits(&self) -> bool {
        let ours = self.checkpoints.lock().unwrap().clone();
        match git_checked(
            &self.repo,
            &["rev-list", &format!("{}..{}", self.base, self.branch)],
        ) {
            Some(o) => o.lines().any(|c| !ours.iter().any(|k| k == c.trim())),
            None => true,
        }
    }
}

/// `git` whose exit status counts: `None` when it fails or times out.
pub fn git_checked(dir: &Path, args: &[&str]) -> Option<String> {
    let mut c = git_program();
    c.current_dir(dir).stdin(Stdio::null()).args(args);
    let o = run_limited(c, Duration::from_secs(60), None).ok()?;
    (o.exit == Some(0) && !o.timed_out && !o.stalled).then_some(o.stdout)
}

/// Most commits kept as refs for one run; past that the worktree itself is kept.
const MAX_KEPT: usize = 20;

/// Where commits that are not part of the result were kept, for the summary ("" when none).
fn kept_note(kept: &[String]) -> String {
    if kept.is_empty() {
        return String::new();
    }
    format!(
        "\nCommits it made that are not part of this result are kept, in case you want them: {} (look: git log -p <ref>; drop: git update-ref -d <ref>).",
        kept.join(", ")
    )
}

pub fn tail(text: &str, max_chars: usize) -> String {
    let n = text.chars().count();
    if n <= max_chars {
        return text.to_string();
    }
    text.chars().skip(n - max_chars).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Done,
    Failed,
    TimedOut,
    Cancelled,
}

pub struct TaskResult {
    pub status: TaskStatus,
    /// What to tell the agent that asked: the tool's own final words plus where its changes are.
    pub summary: String,
}

/// The arguments for one unattended turn of `agent` with `prompt`.
pub fn unattended_argv(agent: &KnownAgent, prompt: &str) -> Vec<String> {
    // A NUL byte stops Command::spawn on Unix; replace it and other control characters (except
    // newline and tab) with spaces before building arguments.
    let cleaned: String = prompt
        .chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    // A task that starts with '-' would be read as an option by the tool. Keep it a plain argument
    // with one leading space after a flag, or a line break when `{prompt}` is a bare positional
    // argument (clap refuses a bare argument starting with '-').
    let args = agent.unattended.unwrap_or(&[]);
    let follows_flag = args
        .iter()
        .position(|a| *a == "{prompt}")
        .and_then(|i| i.checked_sub(1))
        .is_some_and(|i| args[i].starts_with('-'));
    let prompt = if cleaned.starts_with('-') {
        let prefix = if follows_flag { ' ' } else { '\n' };
        format!("{prefix}{cleaned}")
    } else {
        cleaned
    };
    args.iter()
        .map(|a| a.replace("{prompt}", &prompt))
        .collect()
}

/// Like [`unattended_argv`], plus the model flag when a model was chosen and the tool has one.
pub fn unattended_argv_with_model(
    agent: &KnownAgent,
    prompt: &str,
    model: Option<&str>,
) -> Vec<String> {
    let mut argv = unattended_argv(agent, prompt);
    if let (Some(flag), Some(m)) = (agent.model_flag, model.filter(|m| !m.trim().is_empty())) {
        argv.push(flag.to_string());
        argv.push(m.trim().to_string());
    }
    argv
}

/// `agent:<name>` or `agent:<name>:<model>` (a worker model naming an external agent): the name
/// and the optional model. `None` for an ordinary model id.
pub fn parse_agent_model(model: &str) -> Option<(&str, Option<&str>)> {
    let rest = model.strip_prefix(pipishrimp_protocol::EXTERNAL_AGENT_PREFIX)?;
    Some(match rest.split_once(':') {
        Some((name, m)) if !m.is_empty() => (name, Some(m)),
        Some((name, _)) => (name, None),
        None => (rest, None),
    })
}

/// The models an agent's own list command prints (`agy models`, `cursor-agent models`), as ids.
/// Lines look like `id<TAB>Name` or `id - Name`; anything else (headers, notes) is skipped.
pub fn parse_model_list(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        let id = match (line.split_once('\t'), line.split_once(" - ")) {
            (Some((id, _)), _) | (None, Some((id, _))) => id.trim(),
            _ => continue,
        };
        let ok = !id.is_empty()
            && id.len() <= 128
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '/' | ':'));
        if ok && !out.iter().any(|x: &String| x == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// Run the agent's own model-list command (no stdin, session credentials removed) and parse it.
/// Empty when the tool has none, fails, or takes longer than `limit`.
pub fn list_models(found: &Found, limit: Duration) -> Vec<String> {
    let Some(cmd) = found.agent.models else {
        return Vec::new();
    };
    let mut command = clean_command(&found.path);
    command.args(cmd.split_whitespace().skip(1));
    match run_limited(command, limit, None) {
        Ok(o) if o.exit == Some(0) => parse_model_list(&o.stdout),
        _ => Vec::new(),
    }
}

/// `git diff --stat` cut to a few file lines, so that a large change does not push the agent's
/// report out of a summary that keeps only its start. git's closing total is always kept.
pub fn capped_stat(stat: &str) -> String {
    const MAX_FILES: usize = 15;
    const MAX_CHARS: usize = 1500;
    let mut files: Vec<&str> = stat.trim().lines().collect();
    let Some(total) = files.pop() else {
        return String::new();
    };
    let mut out = String::new();
    let mut shown = 0;
    let mut chars = 0;
    for line in files.iter().take(MAX_FILES) {
        chars += line.chars().count() + 1;
        if chars > MAX_CHARS {
            break;
        }
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    if shown < files.len() {
        out.push_str(&format!("... and {} more files\n", files.len() - shown));
    }
    out.push_str(total);
    out
}

/// Run `task` with an external agent in a fresh worktree of the git repository at `work_dir`.
/// Blocking; call it from a blocking thread. The user's checkout is never touched: the changes
/// are left on a branch (or nothing is left when the agent changed no file).
pub fn run_task(
    found: &Found,
    task: &str,
    model: Option<&str>,
    work_dir: &Path,
    limit: Duration,
    cancel: &AtomicBool,
) -> TaskResult {
    let fail = |summary: String| TaskResult {
        status: TaskStatus::Failed,
        summary,
    };
    if found.agent.unattended.is_none() {
        return fail(format!(
            "{} has no verified unattended mode yet, so it cannot be started for a task",
            found.agent.binary
        ));
    }
    let wt = match Worktree::create(work_dir) {
        Ok(w) => w,
        Err(e) => return fail(e),
    };
    let branches_before = wt.branch_names();
    let (dir, prefix, missing_prefix) = wt.work_dir_for(work_dir);
    let noted;
    let task = if missing_prefix {
        noted = format!(
            "{task}\n\nNote: the folder {prefix} is not in the last commit, so you are at the top of the repository instead. Paths above may be relative to {prefix}."
        );
        noted.as_str()
    } else {
        task
    };
    let mut command = clean_command(&found.path);
    command
        .current_dir(&dir)
        .args(unattended_argv_with_model(found.agent, task, model));
    let outcome = match run_limited(command, limit, Some(cancel)) {
        Ok(o) => o,
        Err(e) => {
            wt.discard();
            return fail(format!("could not start {}: {e}", found.agent.binary));
        }
    };
    let name = found.agent.binary;
    let settled = wt.settle(&branches_before, &[], &wt.base, &format!("{name} worker"));
    let files = match settled {
        Settled::UserBranch(_) | Settled::Unrelated | Settled::CommitFailed(_) => Vec::new(),
        _ => wt.changed_files(),
    };
    let nested = match settled {
        Settled::UserBranch(_) | Settled::Unrelated | Settled::CommitFailed(_) => Vec::new(),
        _ => wt.nested_changes(),
    };
    // The handoff keeps two things apart: what the tool said about its work (it may be wrong,
    // e.g. about what is committed) and what pipishrimp checked itself afterwards.
    let said = outcome.stdout.trim();
    // What pipishrimp checked comes first: the orchestrator keeps only the start of a long
    // summary, and the agent's own (unchecked) words come after it.
    let said_block = if said.is_empty() {
        format!("\n\n{name} gave no final message.")
    } else {
        format!(
            "\n\nWhat {name} said (its own words, not checked):\n{}",
            tail(said, 3000)
        )
    };
    let mut summary = String::new();
    let how = if outcome.cancelled {
        "it was cancelled".to_string()
    } else if outcome.timed_out {
        format!("it was stopped at the time limit ({}s)", limit.as_secs())
    } else if outcome.stalled {
        "it was stopped because it produced no output for the idle limit".to_string()
    } else {
        match outcome.exit {
            Some(0) => "it finished normally".to_string(),
            Some(c) => format!("it exited with code {c}"),
            None => "it ended without an exit status".to_string(),
        }
    };
    summary.push_str(&format!("Checked by pipishrimp: {how}; "));
    let kept_as_is = |why: String| {
        format!(
            "{why} Its worktree is left as it is for you to look at: {}",
            wt.path.display()
        )
    };
    let mut broken = false;
    match &settled {
        Settled::UserBranch(b) => {
            broken = true;
            summary.push_str(&kept_as_is(format!(
                "it switched its worktree to your existing branch {b}, so pipishrimp committed nothing there and took nothing from it."
            )));
        }
        Settled::Unrelated => {
            broken = true;
            summary.push_str(&kept_as_is(
                "it left its worktree on a commit that does not come from where it started, so pipishrimp took nothing from it.".to_string(),
            ));
        }
        Settled::CommitFailed(why) => {
            broken = true;
            summary.push_str(&kept_as_is(format!(
                "pipishrimp could not commit what it left ({}), so its edits are uncommitted.",
                commit_failure(why)
            )));
        }
        _ if files.is_empty() && !nested.is_empty() => {
            summary.push_str(&kept_as_is(format!(
                "it changed no files on its branch, but the edits inside {} (a submodule or nested repository) are not on it.",
                nested.join(", ")
            )));
            summary.push_str(&kept_note(&wt.keep_stray_commits().0));
        }
        _ if files.is_empty() => {
            let (kept, all) = wt.keep_stray_commits();
            if all {
                let branch_kept = wt.branch_has_agent_commits();
                wt.discard();
                if branch_kept {
                    summary.push_str(&format!(
                        "its commits add up to no change, so no files changed; they stay on branch {} (look: git log -p {}..{}).",
                        wt.branch, wt.base, wt.branch
                    ));
                } else {
                    summary.push_str("it changed no files, so nothing was kept.");
                }
            } else {
                summary.push_str(&format!(
                    "it changed no files on its branch, but it left commits elsewhere that are not all kept as refs, so its worktree is kept: {}",
                    wt.path.display()
                ));
            }
            summary.push_str(&kept_note(&kept));
        }
        _ => {
            let moved = match &settled {
                Settled::Adopted(b) => format!(
                    " ({name} committed on its own branch {b}; the same commits are on {} too)",
                    wt.branch
                ),
                Settled::LeftAside(b) => format!(
                    " ({name} also committed on {b}, which does not build on that work and was not taken)"
                ),
                _ => String::new(),
            };
            summary.push_str(&format!(
                "it changed {} file(s). They are committed on branch {}{moved} (worktree {}), not in your checkout.\nReview: git diff {}..{}\nKeep:   git merge {}\n{}",
                files.len(),
                wt.branch,
                wt.path.display(),
                wt.base,
                wt.branch,
                wt.branch,
                capped_stat(&wt.diff_stat()),
            ));
            if !nested.is_empty() {
                summary.push_str(&format!(
                    "\nEdits inside {} (a submodule or nested repository) are not on that branch: they are only in the worktree.",
                    nested.join(", ")
                ));
            }
            let (kept, all) = wt.keep_stray_commits();
            summary.push_str(&kept_note(&kept));
            if !all {
                summary.push_str(&format!(
                    "\nSome commits it made are not kept as refs: they are only in the worktree's history ({}); look at them before removing it.",
                    wt.path.display()
                ));
            }
        }
    }
    if missing_prefix {
        summary.push_str(&format!(
            "\nNote: {prefix} is not in your last commit, so it ran at the top of the repository instead."
        ));
    }
    if wt.user_uncommitted > 0 {
        summary.push_str(&format!(
            "\nNote: it started from your last commit; the {} uncommitted change(s) in your checkout were not visible to it.",
            wt.user_uncommitted
        ));
    }
    let err = outcome.stderr.trim();
    // An account out of usage or rate-limited is said first and plainly: the user has to act on it,
    // and the tool may even exit 0 after saying so.
    // Its error output always counts; its answer only when it failed or did nothing and said
    // little: a task about rate limits mentions them in a perfectly good answer.
    let counts = outcome.exit != Some(0) || (files.is_empty() && said.chars().count() < 400);
    let limit = counts
        .then(|| limit_notice(err).or_else(|| limit_notice(said)))
        .flatten();
    if let Some(line) = &limit {
        summary = format!(
            "{name} says your account is out of usage or rate-limited: \"{line}\". Nothing it did can be relied on; top up or wait, or choose another agent or model.\n\n{summary}"
        );
    }
    // Exit 0 with nothing said and nothing changed is not success: it did no work.
    let silent =
        outcome.exit == Some(0) && said.is_empty() && files.is_empty() && nested.is_empty();
    if silent && limit.is_none() {
        summary = format!(
            "{name} ended without saying anything and changed no file, so it did no work. That usually means it could not run the task (for example its account is out of usage or not logged in); run `{name}` yourself to see why.\n\n{summary}"
        );
    }
    let status = if outcome.cancelled {
        TaskStatus::Cancelled
    } else if outcome.timed_out {
        TaskStatus::TimedOut
    } else if outcome.exit == Some(0) && !outcome.stalled && limit.is_none() && !silent && !broken {
        TaskStatus::Done
    } else {
        TaskStatus::Failed
    };
    summary.push_str(&said_block);
    if status == TaskStatus::Failed && !err.is_empty() {
        summary.push_str(&format!("\n\n{name}'s error output:\n{}", tail(err, 1500)));
    }
    TaskResult { status, summary }
}

/// The line of `text` that says the account ran out of usage, credits or quota, or hit a rate
/// limit (the wording of claude, agy, cursor-agent and the providers behind them). Trimmed to 200 chars.
pub fn limit_notice(text: &str) -> Option<String> {
    const SIGNS: [&str; 10] = [
        "out of usage",
        "usage limit",
        "rate limit",
        "rate-limit",
        "quota",
        "out of credits",
        "insufficient credit",
        "credit balance",
        "limit reached",
        "too many requests",
    ];
    text.lines()
        .map(str::trim)
        .find(|l| {
            let l = l.to_lowercase();
            SIGNS.iter().any(|s| l.contains(s))
        })
        .map(|l| l.chars().take(200).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variables_that_name_a_repository_are_removed_from_git_and_agents() {
        for command in [
            git_program(),
            clean_command(Path::new("agy")),
            git_command(Path::new("."), &["status"]),
        ] {
            for var in GIT_REPO_VARS {
                assert!(
                    command.get_envs().any(|(k, v)| k == var && v.is_none()),
                    "{var}: {command:?}"
                );
            }
        }
    }

    #[test]
    fn paths_that_differ_only_in_case_are_not_looked_at_where_case_is_ignored() {
        let repo = plain_repo();
        // Through the index: the disk may hold only one of the two.
        for (name, text) in [("A.md", "upper\n"), ("a.md", "lower\n")] {
            std::fs::write(repo.path().join("blob"), text).unwrap();
            let sha = git(repo.path(), &["hash-object", "-w", "blob"]);
            let entry = format!("100644,{},{name}", sha.trim());
            git(
                repo.path(),
                &["update-index", "--add", "--cacheinfo", &entry],
            );
        }
        std::fs::remove_file(repo.path().join("blob")).unwrap();
        git(repo.path(), &["commit", "-q", "-m", "twins"]);
        git(repo.path(), &["config", "core.ignorecase", "true"]);
        let wt = Worktree::create(repo.path()).unwrap();
        assert_eq!(wt.unseen_case, ["A.md", "a.md"]);
        std::fs::write(wt.path.join("a.md"), "changed\n").unwrap();
        wt.restore();
        std::fs::write(wt.path.join("a.md"), "changed\n").unwrap();
        assert!(wt.uncommitted_lines().is_empty());
        std::fs::write(wt.path.join("new.txt"), "n\n").unwrap();
        wt.checkpoint("stage").unwrap();
        let changed = git(&wt.path, &["diff", "--name-only", "HEAD~1", "HEAD"]);
        assert_eq!(changed.trim(), "new.txt");
        wt.discard();
    }

    #[cfg(unix)]
    #[test]
    fn a_worktree_that_is_not_on_relays_branch_is_refused_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(
            repo.path(),
            &["commit", "-q", "--allow-empty", "-m", "base"],
        );
        let hook = repo.path().join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(&hook, "#!/bin/sh\ngit symbolic-ref HEAD refs/heads/other\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let why = Worktree::create(repo.path()).err().expect("refused");
        assert!(why.contains("is on `"), "{why}");
        assert_eq!(
            git(repo.path(), &["branch", "--list", "relay/*"]).trim(),
            ""
        );
        assert_eq!(git(repo.path(), &["worktree", "list"]).lines().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_worktree_in_the_temp_directory_is_closed_to_others() {
        use std::os::unix::fs::PermissionsExt;
        let repo = tempfile::tempdir().unwrap();
        git(repo.path(), &["init", "-q"]);
        git(
            repo.path(),
            &["commit", "-q", "--allow-empty", "-m", "base"],
        );
        let wt = Worktree::create(repo.path()).unwrap();
        let mode = std::fs::metadata(&wt.path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        wt.discard();
    }

    #[test]
    fn agent_models_and_model_lists_parse() {
        assert_eq!(parse_agent_model("agent:claude"), Some(("claude", None)));
        assert_eq!(
            parse_agent_model("agent:agy:claude-sonnet-5-5-medium"),
            Some(("agy", Some("claude-sonnet-5-5-medium")))
        );
        assert_eq!(parse_agent_model("agent:claude:"), Some(("claude", None)));
        assert_eq!(parse_agent_model("claude-sonnet-5-5"), None);
        // agy prints "id<TAB>Name", cursor-agent prints "id - Name" under a header
        let agy = "gemini-4-neon-high\tGemini 4 Neon (High)\nFetching available models...\n";
        assert_eq!(parse_model_list(agy), ["gemini-4-neon-high"]);
        let cursor =
            "Available models\n\nauto - Auto (current, default)\ngpt-5.3-codex - Codex 5.3\n";
        assert_eq!(parse_model_list(cursor), ["auto", "gpt-5.3-codex"]);
        assert!(parse_model_list("weird line with spaces - x\n").is_empty());
    }

    #[test]
    fn limit_messages_are_recognised() {
        let cursor = "ActionRequiredError: Increase limits for faster responses You're out of usage. Switch to Auto";
        assert!(limit_notice(cursor).unwrap().contains("out of usage"));
        assert!(limit_notice("Error: 429 Too Many Requests").is_some());
        assert!(limit_notice("You have reached your usage limit for today").is_some());
        assert!(limit_notice("Fixed calc.py; all good").is_none());
    }

    #[cfg(unix)]
    fn run_fake(script: &str) -> TaskResult {
        use std::os::unix::fs::PermissionsExt;
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("a.txt"), "x\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-q", "-m", "base"],
        ] {
            git(repo.path(), args);
        }
        let bin = tempfile::tempdir().unwrap();
        let path = bin.path().join("agy");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = Found {
            agent: known("agy").unwrap(),
            path,
            version: None,
        };
        let stop = AtomicBool::new(false);
        run_task(
            &found,
            "do it",
            None,
            repo.path(),
            Duration::from_secs(20),
            &stop,
        )
    }

    #[cfg(unix)]
    #[test]
    fn an_account_out_of_usage_is_a_failure_said_first() {
        let r = run_fake("echo \"You're out of usage. Switch to Auto\" >&2; exit 1");
        assert_eq!(r.status, TaskStatus::Failed);
        assert!(
            r.summary
                .starts_with("agy says your account is out of usage or rate-limited"),
            "{}",
            r.summary
        );
        // even when the tool exits 0 after saying so
        let r = run_fake("echo 'Rate limit exceeded, try later'; exit 0");
        assert_eq!(r.status, TaskStatus::Failed, "{}", r.summary);
    }

    #[cfg(unix)]
    #[test]
    fn a_silent_run_that_changed_nothing_is_not_success() {
        let r = run_fake("exit 0");
        assert_eq!(r.status, TaskStatus::Failed);
        assert!(
            r.summary.contains("did no work") && r.summary.contains("run `agy` yourself"),
            "{}",
            r.summary
        );
        // a normal run is still done
        let r = run_fake("echo y > a.txt; echo changed a.txt");
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(
            r.summary.contains("committed on branch relay/"),
            "{}",
            r.summary
        );
        let r = run_fake("echo y > a.txt; echo 'Added rate limit handling to the client'");
        assert_eq!(
            r.status,
            TaskStatus::Done,
            "a task about rate limits: {}",
            r.summary
        );
        let r = run_fake("echo nothing to change here");
        assert_eq!(r.status, TaskStatus::Done);
        // the agent makes its own branch and commits there: our branch must hold that work
        let r = run_fake(
            "git checkout -q -b my-fix && echo y > a.txt && git -c user.name=a -c user.email=a@a commit -qam fix && echo fixed it",
        );
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(
            r.summary
                .contains("it changed 1 file(s). They are committed on branch relay/")
                && r.summary.contains("committed on its own branch my-fix"),
            "{}",
            r.summary
        );
        // the diff stat is computed on the reported branch: it shows the agent's change
        assert!(r.summary.contains("a.txt | 2 +-"), "{}", r.summary);
        // it commits on its own branch and then switches back to ours, which looks untouched
        let r = run_fake(
            "git checkout -q -b back-again && echo z > a.txt && git -c user.name=a -c user.email=a@a commit -qam fix && git checkout -q - && echo fixed it",
        );
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(
            r.summary.contains("committed on its own branch back-again")
                && r.summary.contains("a.txt | 2 +-"),
            "{}",
            r.summary
        );
        assert_eq!(
            r.status,
            TaskStatus::Done,
            "a run that answered but changed nothing is fine: {}",
            r.summary
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_large_change_leaves_room_for_the_report_and_the_commands() {
        let r = run_fake(
            "i=0; while [ $i -lt 60 ]; do echo y > a_rather_long_file_name_for_the_diff_stat_$i.txt; i=$((i+1)); done; echo 'OPEN: the parser is untested'",
        );
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        // the orchestrator keeps the first 2800 characters
        let kept: String = r.summary.chars().take(2800).collect();
        for part in [
            "Review: git diff",
            "Keep:   git merge",
            "more files",
            "60 files changed",
            "OPEN: the parser is untested",
        ] {
            assert!(kept.contains(part), "{part}: {}", r.summary);
        }
    }

    #[test]
    fn cursor_agent_does_not_wait_without_limit_for_background_shells() {
        let cursor = known("cursor-agent").unwrap();
        assert_eq!(
            unattended_argv(cursor, "fix the tests"),
            [
                "-p",
                "fix the tests",
                "--force",
                "--sandbox",
                "enabled",
                "--background-shell-timeout",
                "120",
            ]
        );
    }

    #[test]
    fn the_model_flag_is_added_only_when_a_model_was_chosen() {
        let agy = known("agy").unwrap();
        // a task that starts with '-' is not an option for the tool
        let argv = unattended_argv(agy, "--version please");
        assert!(argv.iter().all(|a| !a.starts_with("--version")), "{argv:?}");
        assert!(argv.iter().any(|a| a == " --version please"), "{argv:?}");
        let with = unattended_argv_with_model(agy, "task", Some("gemini-4-neon-high"));
        assert_eq!(&with[with.len() - 2..], ["--model", "gemini-4-neon-high"]);
        assert!(!unattended_argv_with_model(agy, "task", None).contains(&"--model".to_string()));
        assert!(
            !unattended_argv_with_model(agy, "task", Some(" ")).contains(&"--model".to_string())
        );
    }

    /// `run_fake`, with `setup` run on the repository first; the repository is returned too.
    #[cfg(unix)]
    fn run_fake_in(setup: impl Fn(&Path), script: &str) -> (TaskResult, tempfile::TempDir) {
        use std::os::unix::fs::PermissionsExt;
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("a.txt"), "x\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-q", "-m", "base"],
        ] {
            git(repo.path(), args);
        }
        setup(repo.path());
        let bin = tempfile::tempdir().unwrap();
        let path = bin.path().join("agy");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = Found {
            agent: known("agy").unwrap(),
            path,
            version: None,
        };
        let stop = AtomicBool::new(false);
        let r = run_task(
            &found,
            "do it",
            None,
            repo.path(),
            Duration::from_secs(20),
            &stop,
        );
        (r, repo)
    }

    #[cfg(unix)]
    #[test]
    fn a_worker_started_in_a_subfolder_works_in_it() {
        let repo = tempfile::tempdir().unwrap();
        let api = repo.path().join("packages/api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(api.join("index.ts"), "x\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-q", "-m", "base"],
        ] {
            git(repo.path(), args);
        }
        let draft = repo.path().join("packages/new");
        std::fs::create_dir_all(&draft).unwrap();
        let bin = tempfile::tempdir().unwrap();
        let path = bin.path().join("agy");
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&path, "#!/bin/sh\necho \"$*\"; echo y > index.ts\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = Found {
            agent: known("agy").unwrap(),
            path,
            version: None,
        };
        let run = |dir: &Path| {
            let stop = AtomicBool::new(false);
            run_task(&found, "do it", None, dir, Duration::from_secs(20), &stop)
        };
        let r = run(&api);
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(
            r.summary.contains("packages/api/index.ts") && r.summary.contains("1 file(s)"),
            "{}",
            r.summary
        );
        // a folder that is not committed yet: at the top, and both sides are told
        let r = run(&draft);
        assert!(
            r.summary.contains("so it ran at the top of the repository"),
            "{}",
            r.summary
        );
        assert!(
            r.summary.contains("you are at the top of the repository"),
            "{}",
            r.summary
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_branch_made_from_someone_elses_commits_is_not_taken_as_the_agents_work() {
        // `git switch develop` with only origin/develop: git makes a local develop from it.
        let (r, _repo) = run_fake_in(
            |p| {
                git(p, &["checkout", "-q", "-b", "tmp"]);
                std::fs::write(p.join("b.txt"), "theirs\n").unwrap();
                git(p, &["add", "-A"]);
                let mut c = Command::new("git");
                c.current_dir(p)
                    .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
                    .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
                    .args([
                        "-c",
                        "user.name=o",
                        "-c",
                        "user.email=o@o",
                        "commit",
                        "-qm",
                        "theirs",
                    ]);
                assert_eq!(
                    run_limited(c, Duration::from_secs(30), None).unwrap().exit,
                    Some(0)
                );
                git(p, &["update-ref", "refs/remotes/origin/develop", "tmp"]);
                git(p, &["checkout", "-q", "-"]);
                git(p, &["branch", "-D", "tmp"]);
            },
            "git switch -q -c develop origin/develop && echo y > a.txt && echo done",
        );
        assert_eq!(r.status, TaskStatus::Failed, "{}", r.summary);
        assert!(
            r.summary.contains("does not come from where it started"),
            "{}",
            r.summary
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_remote_branch_visited_and_left_is_not_adopted_and_discarded_commits_stay_discarded() {
        // It switches to a branch made from someone else's commits and back, changing nothing.
        let (r, _repo) = run_fake_in(
            |p| {
                git(p, &["checkout", "-q", "-b", "tmp"]);
                std::fs::write(p.join("b.txt"), "theirs\n").unwrap();
                git(p, &["add", "-A"]);
                let mut c = Command::new("git");
                c.current_dir(p)
                    .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
                    .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
                    .args([
                        "-c",
                        "user.name=o",
                        "-c",
                        "user.email=o@o",
                        "commit",
                        "-qm",
                        "theirs",
                    ]);
                assert_eq!(
                    run_limited(c, Duration::from_secs(30), None).unwrap().exit,
                    Some(0)
                );
                git(p, &["update-ref", "refs/remotes/origin/develop", "tmp"]);
                git(p, &["checkout", "-q", "-"]);
                git(p, &["branch", "-D", "tmp"]);
            },
            "git switch -q -c develop origin/develop && git switch -q - && echo looked around",
        );
        assert!(
            !r.summary.contains("committed on its own branch develop"),
            "{}",
            r.summary
        );
        assert!(!r.summary.contains("b.txt"), "{}", r.summary);
        // It commits an attempt, then resets it away: nothing is kept.
        let r = run_fake(
            "echo y > a.txt && git -c user.name=a -c user.email=a@a commit -qam try && git reset -q --hard HEAD~1 && echo no change needed",
        );
        assert!(r.summary.contains("it changed no files"), "{}", r.summary);
    }

    #[cfg(unix)]
    #[test]
    fn work_reset_away_on_a_branch_or_left_in_a_rebase_stays_discarded() {
        // On a temporary branch that still exists, committed and reset away.
        let r = run_fake(
            "git switch -q -c try && echo y > a.txt && git -c user.name=a -c user.email=a@a commit -qam tryit && git reset -q --hard HEAD~1 && git switch -q - && echo nothing to do",
        );
        assert!(r.summary.contains("it changed no files"), "{}", r.summary);
        // Rebased on our branch (its picks are in HEAD's log only), then all reset away.
        let r = run_fake(
            "echo 1 > a.txt && git -c user.name=a -c user.email=a@a commit -qam d1 && echo 2 > b.txt && git add b.txt && git -c user.name=a -c user.email=a@a commit -qm e2 && git -c user.name=a -c user.email=a@a rebase -q --force-rebase HEAD~2 && git reset -q --hard HEAD~2 && echo dropped it",
        );
        assert!(r.summary.contains("it changed no files"), "{}", r.summary);
    }

    #[cfg(unix)]
    #[test]
    fn commits_left_on_a_detached_head_are_kept_as_refs_not_taken_as_the_result() {
        let kept_text = |repo: &Path, summary: &str| -> String {
            let r = summary
                .split_whitespace()
                .find(|w| w.starts_with("refs/pipishrimp/kept/"))
                .unwrap_or_else(|| panic!("no kept ref in: {summary}"))
                .trim_end_matches([',', '.', ')'])
                .to_string();
            git(repo, &["show", &format!("{r}:a.txt")])
                .trim()
                .to_string()
        };
        // However HEAD got detached (`git checkout HEAD~0` logs "to HEAD~0", not a sha).
        let (r, repo) = run_fake_in(
            |_| {},
            "git checkout -q HEAD~0 && echo w > a.txt && git -c user.name=a -c user.email=a@a commit -qam fix && git checkout -q - && echo fixed it",
        );
        assert!(r.summary.contains("it changed no files"), "{}", r.summary);
        assert_eq!(kept_text(repo.path(), &r.summary), "w");
        // A rebase on a detached HEAD writes no '(finish)' entry: its result is kept too.
        let (r, repo) = run_fake_in(
            |_| {},
            "git checkout -q --detach && echo 1 > a.txt && git -c user.name=a -c user.email=a@a commit -qam c1 && echo 2 > b.txt && git add b.txt && git -c user.name=a -c user.email=a@a commit -qm c2 && git -c user.name=a -c user.email=a@a rebase -q --force-rebase HEAD~2 && git checkout -q - && echo done",
        );
        assert_eq!(kept_text(repo.path(), &r.summary), "1");
        // A separate detached commit, then many amended versions of another, all reset away:
        // every one is kept, none crowds out the others.
        let (r, repo) = run_fake_in(
            |_| {},
            "git checkout -q --detach && echo d > d.txt && git add d.txt && git -c user.name=a -c user.email=a@a commit -qm D && git checkout -q - && echo 0 > a.txt && git -c user.name=a -c user.email=a@a commit -qam B0 && for i in 1 2 3 4 5 6; do echo $i > a.txt; git -c user.name=a -c user.email=a@a commit -q --amend -am B$i; done && git reset -q --hard HEAD~1 && echo dropped",
        );
        let refs = git(
            repo.path(),
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/pipishrimp/kept/",
            ],
        );
        let has_d = refs
            .lines()
            .any(|r| git(repo.path(), &["show", &format!("{r}:d.txt")]).trim() == "d");
        assert!(
            has_d,
            "the detached commit D was not kept: {refs}\n{}",
            r.summary
        );
        // A commit hidden under a merge with someone else's older branch, or under its own
        // revert: not lost (a ref or the kept worktree holds it).
        let (r, repo) = run_fake_in(
            |p| {
                git(p, &["checkout", "-q", "-b", "develop"]);
                std::fs::write(p.join("o.txt"), "old\n").unwrap();
                git(p, &["add", "-A"]);
                let mut c = Command::new("git");
                c.current_dir(p)
                    .env("GIT_COMMITTER_DATE", "2020-01-01T00:00:00Z")
                    .env("GIT_AUTHOR_DATE", "2020-01-01T00:00:00Z")
                    .args(["-c", "user.name=o", "-c", "user.email=o@o", "commit", "-qm", "old"]);
                assert_eq!(run_limited(c, Duration::from_secs(30), None).unwrap().exit, Some(0));
                git(p, &["checkout", "-q", "-"]);
            },
            "git checkout -q --detach && echo w > w.txt && git add w.txt && git -c user.name=a -c user.email=a@a commit -qm X && git -c user.name=a -c user.email=a@a merge -q --no-edit develop && git checkout -q - && echo merged",
        );
        let x_kept = git(
            repo.path(),
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/pipishrimp/kept/",
            ],
        )
        .lines()
        .any(|r| git(repo.path(), &["show", &format!("{r}:w.txt")]).trim() == "w");
        assert!(
            x_kept || r.summary.contains("worktree is kept"),
            "commit X was lost: {}",
            r.summary
        );
        // A user whose git config sets author.name: our checkpoint is still ours, no branch stays.
        let (r, repo) = run_fake_in(
            |p| {
                git(p, &["config", "author.name", "Alice"]);
            },
            "echo nothing to change",
        );
        assert!(
            r.summary
                .contains("it changed no files, so nothing was kept"),
            "{}",
            r.summary
        );
        assert!(
            !git(repo.path(), &["branch", "--list", "relay/*"]).contains("relay/"),
            "a branch with only our checkpoint was kept"
        );
        // A commit and its revert: no change in the end, but the commits are its work.
        let (r, repo) = run_fake_in(
            |_| {},
            "echo w > w.txt && git add w.txt && git -c user.name=a -c user.email=a@a commit -qm X && git -c user.name=a -c user.email=a@a revert -q --no-edit HEAD && echo undone",
        );
        let branch = r
            .summary
            .split_whitespace()
            .find(|w| w.starts_with("relay/"))
            .unwrap_or_else(|| panic!("{}", r.summary))
            .trim_end_matches([',', '.', ')', ':'])
            .to_string();
        assert!(
            git(repo.path(), &["log", "--format=%s", &branch]).contains("X"),
            "{}",
            r.summary
        );
        // Committed on our branch, then went back to look at the original code: the work stays.
        let r = run_fake(
            "echo v > a.txt && git -c user.name=a -c user.email=a@a commit -qam work && git checkout -q HEAD~1 && echo compared",
        );
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(r.summary.contains("a.txt | 2 +-"), "{}", r.summary);
    }

    #[cfg(unix)]
    #[test]
    fn a_worktree_that_fails_to_check_out_is_removed() {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("a.txt"), "x\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-q", "-m", "base"],
        ] {
            git(repo.path(), args);
        }
        use std::os::unix::fs::PermissionsExt;
        let hook = repo.path().join(".git/hooks/post-checkout");
        std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let before = git(repo.path(), &["worktree", "list"]).lines().count();
        assert!(Worktree::create(repo.path()).is_err());
        assert_eq!(
            git(repo.path(), &["worktree", "list"]).lines().count(),
            before
        );
        assert!(!git(repo.path(), &["branch", "--list", "relay/*"]).contains("relay/"));
    }

    #[cfg(unix)]
    #[test]
    fn cancelling_worktree_create_stops_checkout_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;
        let repo = tempfile::tempdir().unwrap();
        let rec = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("a.txt"), "x\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-q", "-m", "base"],
        ] {
            git(repo.path(), args);
        }
        let hook_pid_file = rec.path().join("hook.pid");
        let child_pid_file = rec.path().join("child.pid");
        let hook = repo.path().join(".git/hooks/post-checkout");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nsleep 30 &\nchild=$!\necho \"$child\" > {}\necho $$ > {}\nwait \"$child\"\n",
                child_pid_file.display(),
                hook_pid_file.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let before = git(repo.path(), &["worktree", "list"]).lines().count();
        let wait_pid = |path: &Path| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(text) = std::fs::read_to_string(path) {
                    if let Ok(pid) = text.trim().parse::<i32>() {
                        return pid;
                    }
                }
                assert!(Instant::now() < deadline, "pid file never appeared");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let wait_gone = |pid: i32| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                // SAFETY: signal 0 only checks whether the process exists.
                let rc = unsafe { libc::kill(pid, 0) };
                if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                    return true;
                }
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let cancel = AtomicBool::new(false);
        let (res, hook_pid, child_pid) = std::thread::scope(|s| {
            let stopper = s.spawn(|| {
                let hook_pid = wait_pid(&hook_pid_file);
                let child_pid = wait_pid(&child_pid_file);
                cancel.store(true, Ordering::SeqCst);
                (hook_pid, child_pid)
            });
            let res = Worktree::create_with_cancel(repo.path(), Some(&cancel));
            let (hook_pid, child_pid) = stopper.join().unwrap();
            (res, hook_pid, child_pid)
        });
        assert!(
            res.err().is_some_and(|e| e.contains("cancelled")),
            "expected cancelled error"
        );
        assert!(wait_gone(hook_pid), "hook alive");
        assert!(wait_gone(child_pid), "child alive");
        assert_eq!(
            git(repo.path(), &["worktree", "list"]).lines().count(),
            before
        );
        assert!(!git(repo.path(), &["branch", "--list", "relay/*"]).contains("relay/"));
        // Already-cancelled flag returns immediately without spawning the hook.
        let started = Instant::now();
        assert!(Worktree::create_with_cancel(repo.path(), Some(&cancel))
            .err()
            .is_some_and(|e| e.contains("cancelled")));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            git(repo.path(), &["worktree", "list"]).lines().count(),
            before
        );
    }

    #[cfg(unix)]
    #[test]
    fn switching_to_the_users_own_branch_commits_nothing_there() {
        let (r, repo) = run_fake_in(
            |p| {
                git(p, &["branch", "develop"]);
            },
            "git checkout -q develop && echo y > a.txt && echo done on develop",
        );
        assert_eq!(r.status, TaskStatus::Failed, "{}", r.summary);
        assert!(
            r.summary.contains("your existing branch develop"),
            "{}",
            r.summary
        );
        let commits = git(repo.path(), &["rev-list", "--count", "develop"]);
        assert_eq!(
            commits.trim(),
            "1",
            "nothing was committed on the user's branch"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_refusing_hook_or_signing_setting_does_not_lose_the_work() {
        use std::os::unix::fs::PermissionsExt;
        let (r, _repo) = run_fake_in(
            |p| {
                // `--no-verify` skips the first, not the second.
                for name in ["pre-commit", "prepare-commit-msg"] {
                    let hook = p.join(".git/hooks").join(name);
                    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
                    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))
                        .unwrap();
                }
                git(p, &["config", "commit.gpgsign", "true"]);
                git(p, &["config", "gpg.program", "false"]);
            },
            "echo y > a.txt && echo edited",
        );
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(r.summary.contains("a.txt | 2 +-"), "{}", r.summary);
    }

    #[cfg(unix)]
    #[test]
    fn a_branch_someone_else_made_meanwhile_is_not_taken() {
        // a commit put on a new branch without this worktree ever checking it out (as another
        // worker or the user would), while this agent only answers
        let script = "echo z > b.txt && git add b.txt && T=$(git write-tree) && \
            C=$(echo m | git -c user.name=a -c user.email=a@a commit-tree $T -p HEAD) && \
            git update-ref refs/heads/relay/someone-else $C && git reset -q && rm b.txt && echo answered";
        let (r, _repo) = run_fake_in(|_| {}, script);
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(r.summary.contains("it changed no files"), "{}", r.summary);
    }

    #[cfg(unix)]
    #[test]
    fn a_background_process_it_left_running_does_not_hold_us() {
        let t = std::time::Instant::now();
        let (r, _repo) = run_fake_in(|_| {}, "sleep 30 & echo y > a.txt; echo started a server");
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn a_rate_limit_warning_in_a_run_that_did_its_work_is_not_a_failure() {
        let (r, _repo) = run_fake_in(
            |_| {},
            "echo 'warning: rate limit approaching' >&2; echo y > a.txt; echo done",
        );
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
    }

    #[cfg(unix)]
    #[test]
    fn uncommitted_changes_in_the_users_checkout_are_mentioned() {
        let (r, _repo) = run_fake_in(
            |p| std::fs::write(p.join("draft.txt"), "wip").unwrap(),
            "echo y > a.txt; echo done",
        );
        assert!(
            r.summary
                .contains("the 1 uncommitted change(s) in your checkout were not visible to it"),
            "{}",
            r.summary
        );
    }

    #[test]
    fn grok_is_relayable_with_a_model_and_only_checked_agents_stream() {
        // qwen stands in for an agent that still has no verified unattended mode. grok used to be
        // in that set; it was run and checked, so relay may start it.
        let grok = known("grok").unwrap();
        assert!(grok.unattended.is_some());
        assert_eq!(grok.model_flag, Some("--model"));
        assert!(known("qwen").unwrap().unattended.is_none());
        assert!(known("opencode").unwrap().unattended.is_none());
        assert!(known("copilot").unwrap().unattended.is_none());
        let stream = Some(&["--output-format", "stream-json"][..]);
        assert_eq!(grok.stream_args, stream);
        assert_eq!(known("agy").unwrap().stream_args, stream);
        assert_eq!(known("cursor-agent").unwrap().stream_args, stream);
        assert!(known("claude").unwrap().unattended.is_some());
        assert_eq!(
            known("claude").unwrap().stream_args,
            Some(&["--output-format", "stream-json", "--verbose"][..])
        );
        for bin in ["opencode", "qwen", "copilot"] {
            assert!(known(bin).unwrap().stream_args.is_none(), "{bin}");
        }
        let argv = unattended_argv_with_model(grok, "fix the tests", Some("grok-4.7"));
        assert_eq!(
            argv,
            [
                "-p",
                "fix the tests",
                "--permission-mode",
                "auto",
                "--sandbox",
                "workspace",
                "--background-wait-timeout",
                "120",
                "--model",
                "grok-4.7",
            ]
        );
        // stream flags stay on `stream_args`; the caller adds them when it wants events.
        assert!(!argv.iter().any(|a| a == "--output-format"));
        assert_eq!(
            unattended_argv_with_model(grok, "fix the tests", None),
            [
                "-p",
                "fix the tests",
                "--permission-mode",
                "auto",
                "--sandbox",
                "workspace",
                "--background-wait-timeout",
                "120",
            ]
        );
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        // A startup file named by the environment would run on `sh -c` and could touch the user's
        // home or print extra bytes into the output under test.
        command.env_remove("BASH_ENV");
        command.env_remove("ENV");
        command
    }

    #[cfg(unix)]
    #[test]
    fn run_limited_still_keeps_lossy_output_and_does_not_stall() {
        let outcome = run_limited(sh(r"printf 'ok\377\n'"), Duration::from_secs(2), None).unwrap();
        assert_eq!(outcome.exit, Some(0));
        assert!(!outcome.stalled && !outcome.timed_out && !outcome.cancelled);
        assert!(outcome.stdout.contains("ok"));
        assert!(outcome.stdout.contains('\u{FFFD}'), "{}", outcome.stdout);
        let started = Instant::now();
        let outcome = run_limited(sh("sleep 30"), Duration::from_millis(300), None).unwrap();
        assert!(outcome.timed_out && !outcome.stalled && outcome.exit.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn watched_lines_arrive_while_the_child_is_still_running() {
        let mut seen: Vec<(String, Instant)> = Vec::new();
        let outcome = run_watched(
            sh("/bin/echo one; sleep 0.4; /bin/echo two; sleep 0.4; /bin/echo three"),
            Duration::from_secs(5),
            Some(Duration::from_secs(3)),
            None,
            &mut |line| {
                seen.push((line.to_string(), Instant::now()));
                false
            },
        )
        .unwrap();
        let returned = Instant::now();
        assert_eq!(
            seen.iter().map(|(s, _)| s.as_str()).collect::<Vec<_>>(),
            ["one", "two", "three"]
        );
        assert!(
            seen[2].1.saturating_duration_since(seen[0].1) >= Duration::from_millis(500),
            "lines were held until the child exited: {:?}",
            seen
        );
        assert!(
            returned.saturating_duration_since(seen[0].1) >= Duration::from_millis(500),
            "the first line was not delivered while the child was still running"
        );
        assert_eq!(outcome.exit, Some(0));
        assert!(!outcome.stalled && !outcome.timed_out && !outcome.cancelled);
        assert_eq!(outcome.stdout, "one\ntwo\nthree\n");
    }

    #[cfg(unix)]
    #[test]
    fn watched_idle_stops_a_silent_child() {
        let started = Instant::now();
        let mut lines = Vec::new();
        let outcome = run_watched(
            sh("/bin/echo hi; sleep 30"),
            Duration::from_secs(5),
            Some(Duration::from_millis(300)),
            None,
            &mut |line| {
                lines.push(line.to_string());
                false
            },
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(outcome.stalled, "timed_out={}", outcome.timed_out);
        assert!(!outcome.timed_out && !outcome.cancelled && outcome.exit.is_none());
        assert_eq!(lines, ["hi"]);
        assert_eq!(outcome.stdout, "hi\n");
        assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn watched_stderr_does_not_count_as_activity() {
        let started = Instant::now();
        let mut lines = Vec::new();
        let outcome = run_watched(
            sh("/bin/echo busy >&2; sleep 30"),
            Duration::from_secs(5),
            Some(Duration::from_millis(300)),
            None,
            &mut |line| {
                lines.push(line.to_string());
                false
            },
        )
        .unwrap();
        assert!(lines.is_empty(), "{lines:?}");
        assert!(outcome.stalled && !outcome.timed_out);
        assert!(outcome.stderr.contains("busy"), "{}", outcome.stderr);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn watched_idle_does_not_run_while_a_tool_is_busy() {
        let started = Instant::now();
        let mut lines = Vec::new();
        let outcome = run_watched(
            sh("/bin/echo tool; sleep 0.8; /bin/echo done"),
            Duration::from_secs(5),
            Some(Duration::from_millis(250)),
            None,
            &mut |line| {
                lines.push(line.to_string());
                line == "tool"
            },
        )
        .unwrap();
        assert_eq!(lines, ["tool", "done"]);
        assert_eq!(outcome.exit, Some(0));
        assert!(!outcome.stalled && !outcome.timed_out);
        assert!(
            started.elapsed() >= Duration::from_millis(600),
            "{:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn watched_time_limit_wins_over_a_busy_tool() {
        let started = Instant::now();
        let outcome = run_watched(
            sh("/bin/echo tool; sleep 30"),
            Duration::from_millis(500),
            Some(Duration::from_millis(150)),
            None,
            &mut |_| true,
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(outcome.timed_out, "stalled={}", outcome.stalled);
        assert!(!outcome.stalled && !outcome.cancelled && outcome.exit.is_none());
        assert!(outcome.stdout.contains("tool"));
        assert!(elapsed >= Duration::from_millis(450), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn watched_idle_handles_lines_already_queued() {
        // Three lines are written at once. Handling each takes longer than a slice of the idle
        // limit, and a fourth line is written only after that. Stalling on the clock while those
        // lines sit in the queue would kill the child before it prints the fourth.
        let mut lines = Vec::new();
        let outcome = run_watched(
            sh("/bin/echo 1; /bin/echo 2; /bin/echo 3; sleep 0.5; /bin/echo 4; sleep 30"),
            Duration::from_secs(3),
            Some(Duration::from_millis(400)),
            None,
            &mut |line| {
                lines.push(line.to_string());
                std::thread::sleep(Duration::from_millis(100));
                false
            },
        )
        .unwrap();
        assert_eq!(lines, ["1", "2", "3", "4"]);
        assert!(outcome.stalled, "timed_out={}", outcome.timed_out);
        assert!(!outcome.timed_out && outcome.exit.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn watched_delivers_a_last_line_without_a_newline() {
        let mut lines = Vec::new();
        let outcome = run_watched(
            sh(r"printf 'a\nb'"),
            Duration::from_secs(2),
            Some(Duration::from_secs(2)),
            None,
            &mut |line| {
                lines.push(line.to_string());
                false
            },
        )
        .unwrap();
        assert_eq!(lines, ["a", "b"]);
        assert_eq!(outcome.stdout, "a\nb");
        assert_eq!(outcome.exit, Some(0));
        assert!(!outcome.stalled && !outcome.timed_out);
    }

    #[cfg(unix)]
    #[test]
    fn watched_keeps_invalid_utf8_as_a_lossy_line() {
        let mut lines = Vec::new();
        let outcome = run_watched(
            sh(r"printf 'ok\377\nmore'"),
            Duration::from_secs(2),
            None,
            None,
            &mut |line| {
                lines.push(line.to_string());
                false
            },
        )
        .unwrap();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].starts_with("ok"), "{lines:?}");
        assert!(lines[0].contains('\u{FFFD}'), "{lines:?}");
        assert_eq!(lines[1], "more");
        assert!(outcome.stdout.contains('\u{FFFD}'));
        assert!(outcome.stdout.contains("more"));
        assert_eq!(outcome.exit, Some(0));
        assert!(!outcome.stalled);
    }

    #[cfg(unix)]
    #[test]
    fn watched_does_not_wait_on_a_background_child_holding_the_pipe() {
        let started = Instant::now();
        let outcome = run_watched(
            sh("sleep 4 & /bin/echo up"),
            Duration::from_secs(2),
            Some(Duration::from_secs(2)),
            None,
            &mut |_| false,
        )
        .unwrap();
        assert_eq!(outcome.exit, Some(0), "stalled={}", outcome.stalled);
        assert!(!outcome.timed_out && !outcome.stalled);
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "{:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[test]
    fn watched_cancel_is_not_an_idle_stop_or_a_time_limit() {
        let cancel = AtomicBool::new(true);
        let started = Instant::now();
        let outcome = run_watched(
            sh("sleep 30"),
            Duration::from_secs(5),
            Some(Duration::from_secs(5)),
            Some(&cancel),
            &mut |_| false,
        )
        .unwrap();
        assert!(outcome.cancelled);
        assert!(!outcome.timed_out && !outcome.stalled && outcome.exit.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn stdout_grows_past_the_cap_before_it_is_trimmed() {
        let mut buf = String::new();
        append_capped(&mut buf, &vec![b'a'; STDOUT_CAP]);
        append_capped(&mut buf, b"hello");
        // One more line at the cap must not slide the whole 16 MiB down.
        assert!(buf.len() > STDOUT_CAP);
        assert!(buf.starts_with('a'));
        assert!(buf.ends_with("hello"));
        assert!(buf.len() <= STDOUT_CAP.saturating_add(STDOUT_SLACK));

        let mut extra = vec![b'z'; STDOUT_SLACK];
        extra.extend_from_slice(b"TAIL");
        append_capped(&mut buf, &extra);
        assert_eq!(buf.len(), STDOUT_CAP);
        assert_eq!(buf.as_bytes()[0], b'z');
        assert!(buf.ends_with("TAIL"));

        // The outcome trim uses the same cut, and must not split a multibyte character.
        // '你' is 3 bytes sitting on the cut (keep the last CAP bytes of a CAP+2 buffer).
        let mut wide = String::new();
        wide.push('你');
        wide.push_str(&"b".repeat(STDOUT_CAP - 1));
        assert_eq!(wide.len(), STDOUT_CAP + 2);
        trim_stdout(&mut wide);
        assert_eq!(wide.len(), STDOUT_CAP - 1);
        assert!(wide.chars().all(|c| c == 'b'));
        assert!(wide.is_char_boundary(0));
    }

    #[cfg(unix)]
    #[test]
    fn watched_stdout_is_trimmed_to_the_cap() {
        // More than the cap, in a handful of large lines. The outcome keeps the tail.
        let mut command = sh(
            r#"/usr/bin/python3 -I -B -c 'import sys; d=b"HEAD\n"+(b"M"*1048576+b"\n")*18+b"TAIL\n"; sys.stdout.buffer.write(d); sys.stdout.buffer.flush()'"#,
        );
        command.env("HOME", std::env::temp_dir());
        command.env_remove("PYTHONSTARTUP");
        command.env_remove("PYTHONPATH");
        command.env_remove("PYTHONHOME");
        command.env("PYTHONDONTWRITEBYTECODE", "1");
        let outcome =
            run_watched(command, Duration::from_secs(3), None, None, &mut |_| false).unwrap();
        assert_eq!(
            outcome.exit,
            Some(0),
            "stalled={} timed_out={} stderr={}",
            outcome.stalled,
            outcome.timed_out,
            outcome.stderr
        );
        assert!(!outcome.timed_out && !outcome.stalled);
        assert_eq!(outcome.stdout.len(), STDOUT_CAP);
        assert!(
            outcome.stdout.ends_with("TAIL\n"),
            "{}",
            outcome.stdout.len()
        );
        assert!(!outcome.stdout.contains("HEAD"));
    }

    #[test]
    fn flush_ready_remembers_how_far_it_searched() {
        let bus = LineBus::new();
        let mut buf = Vec::new();
        let mut scanned = 0usize;
        // Same size as one read. The cursor sits at the end of a newline-free prefix, and a
        // newline written on that boundary is still part of the line.
        let data = vec![b'a'; 20_000];
        for chunk in data.chunks(8192) {
            buf.extend_from_slice(chunk);
            assert!(flush_ready(&mut buf, &bus, &mut scanned));
            assert_eq!(scanned, buf.len());
            assert!(matches!(bus.pop(None), Popped::Empty));
        }
        buf.extend_from_slice(b"\nrest");
        assert!(flush_ready(&mut buf, &bus, &mut scanned));
        match bus.pop(None) {
            Popped::Line(line) => {
                assert_eq!(line.len(), 20_001);
                assert!(line[..20_000].iter().all(|b| *b == b'a'));
                assert_eq!(*line.last().unwrap(), b'\n');
            }
            Popped::Empty => panic!("missing line"),
            Popped::Done => panic!("bus closed"),
        }
        assert_eq!(buf.as_slice(), b"rest".as_slice());
        assert_eq!(scanned, buf.len());

        buf.extend_from_slice(b"\nTWO\n");
        assert!(flush_ready(&mut buf, &bus, &mut scanned));
        match (bus.pop(None), bus.pop(None)) {
            (Popped::Line(first), Popped::Line(second)) => {
                assert_eq!(first.as_slice(), b"rest\n".as_slice());
                assert_eq!(second.as_slice(), b"TWO\n".as_slice());
            }
            _ => panic!("expected two lines"),
        }
        assert!(buf.is_empty());
        assert_eq!(scanned, 0);
        assert!(matches!(bus.pop(None), Popped::Empty));

        // A searched prefix, then a line that crosses LINE_CAP, newline included.
        buf.extend(std::iter::repeat_n(b'd', 100));
        assert!(flush_ready(&mut buf, &bus, &mut scanned));
        assert_eq!(scanned, 100);
        buf.extend(std::iter::repeat_n(b'e', LINE_CAP));
        buf.push(b'\n');
        buf.extend_from_slice(b"Z");
        assert!(flush_ready(&mut buf, &bus, &mut scanned));
        match (bus.pop(None), bus.pop(None)) {
            (Popped::Line(first), Popped::Line(second)) => {
                assert_eq!(first.len(), LINE_CAP);
                assert!(first[..100].iter().all(|b| *b == b'd'));
                assert!(first[100..].iter().all(|b| *b == b'e'));
                assert_eq!(second.len(), 101);
                assert!(second[..100].iter().all(|b| *b == b'e'));
                assert_eq!(second[100], b'\n');
            }
            _ => panic!("expected the long line split at the cap"),
        }
        assert_eq!(buf.as_slice(), b"Z".as_slice());
        assert_eq!(scanned, 1);
        assert!(matches!(bus.pop(None), Popped::Empty));
    }

    fn finished_reader(bytes: &'static [u8]) -> (Arc<LineBus>, std::thread::JoinHandle<()>) {
        let bus = Arc::new(LineBus::new());
        let reading = Arc::clone(&bus);
        let handle = std::thread::spawn(move || {
            read_stdout_lines(std::io::Cursor::new(bytes), &reading);
            reading.close();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.is_finished() {
            assert!(Instant::now() < deadline, "reader did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
        (bus, handle)
    }

    #[test]
    fn abandon_hands_over_lines_a_finished_reader_already_queued() {
        let (bus, handle) = finished_reader(b"one\ntwo\npartial");
        let mut got = Vec::new();
        let mut stdout = String::new();
        abandon(&bus, &handle, &mut stdout, &mut |line| {
            got.push(line.to_string());
            false
        });
        assert_eq!(
            got,
            vec!["one".to_string(), "two".to_string(), "partial".to_string()]
        );
        assert_eq!(stdout.matches("one").count(), 1, "{stdout}");
        assert_eq!(stdout.matches("two").count(), 1, "{stdout}");
        assert_eq!(stdout.matches("partial").count(), 1, "{stdout}");
        let _ = handle.join();
    }

    #[test]
    fn lines_already_popped_are_not_delivered_again_on_abandon() {
        let (bus, handle) = finished_reader(b"one\ntwo\npartial");
        let mut got = Vec::new();
        while let Popped::Line(raw) = bus.pop(None) {
            got.push(line_text(&raw));
        }
        let mut stdout = String::new();
        abandon(&bus, &handle, &mut stdout, &mut |line| {
            got.push(line.to_string());
            false
        });
        assert_eq!(
            got,
            vec!["one".to_string(), "two".to_string(), "partial".to_string()]
        );
        assert!(stdout.is_empty(), "{stdout}");
        let _ = handle.join();
    }

    #[test]
    fn a_line_split_after_close_is_kept() {
        let bus = LineBus::new();
        bus.close();
        let mut buf = b"hello\nworld".to_vec();
        let mut scanned = 0usize;
        assert!(!flush_ready(&mut buf, &bus, &mut scanned));
        let taken = bus.close_and_take();
        let mut all = Vec::new();
        for line in &taken.lines {
            all.extend_from_slice(line);
        }
        if let Some(line) = &taken.staged {
            all.extend_from_slice(line);
        }
        all.extend_from_slice(&taken.tail);
        assert_eq!(all, b"hello\nworld");
    }

    #[test]
    fn a_queued_line_does_not_leave_its_prefix_in_the_tail() {
        let bus = LineBus::new();
        let mut buf = b"hel".to_vec();
        assert!(bus.park_partial(&buf));
        let mut scanned = 0usize;
        assert!(bus.consume_chunk(&mut buf, &mut scanned, b"lo\nZ"));
        let taken = bus.close_and_take();
        let queued: Vec<Vec<u8>> = taken.lines.into_iter().chain(taken.staged).collect();
        assert_eq!(queued, vec![b"hello\n".to_vec()]);
        assert_eq!(taken.tail, b"Z");
    }

    #[test]
    fn a_chunk_read_after_close_does_not_repeat_the_parked_prefix() {
        let bus = LineBus::new();
        let mut buf = b"hel".to_vec();
        assert!(bus.park_partial(&buf));
        let first = bus.close_and_take();
        assert_eq!(first.tail, b"hel");
        let mut scanned = 0usize;
        assert!(!bus.consume_chunk(&mut buf, &mut scanned, b"lo\n"));
        let second = bus.take_leftover();
        assert_eq!(second.tail, b"lo\n");
        assert!(second.lines.is_empty());
        assert!(second.staged.is_none());
    }

    #[test]
    fn abandon_keeps_the_newest_lines_when_the_reader_is_still_running() {
        let bus = Arc::new(LineBus::new());
        let n = ABANDON_KEEP + 1000;
        for i in 0..n {
            assert!(bus.push(format!("L{i}\n").into_bytes()));
        }
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let _ = rx.recv();
        });
        let started = Instant::now();
        let mut got = Vec::new();
        let mut stdout = String::new();
        abandon(&bus, &handle, &mut stdout, &mut |line| {
            got.push(line.to_string());
            false
        });
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(got.len(), ABANDON_KEEP);
        assert_eq!(got[0], format!("L{}", n - ABANDON_KEEP));
        let last = format!("L{}", n - 1);
        assert_eq!(got.last().map(String::as_str), Some(last.as_str()));
        assert!(!got.iter().any(|line| line == "L0"));
        let _ = tx.send(());
        let _ = handle.join();
    }

    #[test]
    fn abandon_returns_while_a_push_is_blocked_on_a_full_queue() {
        let bus = Arc::new(LineBus::new());
        assert!(bus.push(vec![b'x'; STDOUT_CAP]));
        let pushing = Arc::clone(&bus);
        let handle = std::thread::spawn(move || {
            let _ = pushing.push(b"last-line\n".to_vec());
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !bus.line_is_staged() {
            assert!(Instant::now() < deadline, "push did not block");
            std::thread::sleep(Duration::from_millis(1));
        }
        let started = Instant::now();
        let mut got_queued = false;
        let mut got_last = false;
        let mut stdout = String::new();
        abandon(&bus, &handle, &mut stdout, &mut |line| {
            if line == "last-line" {
                got_last = true;
            } else if !line.is_empty() && line.as_bytes().iter().all(|b| *b == b'x') {
                got_queued = true;
            }
            false
        });
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        let joined = Instant::now();
        while !handle.is_finished() {
            assert!(
                joined.elapsed() < Duration::from_secs(1),
                "push stayed blocked"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = handle.join();
        assert!(got_queued, "the queued line was dropped");
        assert!(got_last, "the staged line was dropped");
    }

    #[cfg(unix)]
    #[test]
    fn watched_flood_of_lines_still_hits_the_time_limit_and_cancel() {
        // `yes` never pauses. Draining it without a bound would not come back to the
        // time limit, and the copy after the kill would not come back either.
        let started = Instant::now();
        let outcome = run_watched(
            sh("exec /usr/bin/yes"),
            Duration::from_millis(300),
            None,
            None,
            &mut |_| false,
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(outcome.timed_out, "stalled={}", outcome.stalled);
        assert!(!outcome.stalled && !outcome.cancelled && outcome.exit.is_none());
        assert!(outcome.stdout.contains('y'), "{}", outcome.stdout.len());
        assert!(outcome.stdout.len() <= STDOUT_CAP);
        assert!(elapsed >= Duration::from_millis(250), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");

        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        let outcome = std::thread::scope(|scope| {
            let _tick = scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                cancel.store(true, Ordering::Relaxed);
            });
            run_watched(
                sh("exec /usr/bin/yes"),
                Duration::from_secs(30),
                None,
                Some(&cancel),
                &mut |_| false,
            )
            .unwrap()
        });
        let elapsed = started.elapsed();
        assert!(outcome.cancelled, "timed_out={}", outcome.timed_out);
        assert!(!outcome.timed_out && !outcome.stalled && outcome.exit.is_none());
        assert!(elapsed >= Duration::from_millis(80), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
    }

    /// A grandchild that called `setsid` (or Python `os.setsid`) is outside the process group, so
    /// killing the group does not close the pipes it inherited. `None` when this machine has no
    /// such tool: the test skips.
    #[cfg(unix)]
    fn detached_grandchild(kind: Detached) -> Option<Command> {
        if perl_can_leave_the_session() {
            let mut command = Command::new("perl");
            command.arg("-MPOSIX").arg("-e").arg(kind.perl());
            isolate_child(&mut command);
            return Some(command);
        }
        if let Some(python) = python_can_leave_the_session() {
            let mut command = Command::new(python);
            command.arg("-I").arg("-B").arg("-c").arg(kind.python());
            isolate_child(&mut command);
            return Some(command);
        }
        None
    }

    #[cfg(unix)]
    fn isolate_child(command: &mut Command) {
        // A startup file or the real HOME must not be touched by the probe or the child.
        command.env("HOME", std::env::temp_dir());
        command.env_remove("BASH_ENV");
        command.env_remove("ENV");
        command.env_remove("PERL5OPT");
        command.env_remove("PERL5LIB");
        command.env_remove("PERLLIB");
        command.env_remove("PYTHONSTARTUP");
        command.env_remove("PYTHONPATH");
        command.env_remove("PYTHONHOME");
        command.env("PYTHONDONTWRITEBYTECODE", "1");
        command.env("PYTHONNOUSERSITE", "1");
        command.env("PYTHONUNBUFFERED", "1");
        command.stdin(Stdio::null());
    }

    #[cfg(unix)]
    fn tool_status_ok(mut command: Command) -> bool {
        command.stdout(Stdio::null()).stderr(Stdio::null());
        command.status().is_ok_and(|status| status.success())
    }

    #[cfg(unix)]
    fn perl_can_leave_the_session() -> bool {
        let mut command = Command::new("perl");
        command.arg("-MPOSIX").arg("-e").arg(
            r#"pipe(my $r, my $w) or exit 1; my $pid = fork(); exit 1 unless defined $pid; if ($pid == 0) { close $r; POSIX::setsid() or exit 1; print $w "1"; close $w; exit 0 } close $w; sysread($r, my $buf, 1); exit($buf eq "1" ? 0 : 1);"#,
        );
        isolate_child(&mut command);
        tool_status_ok(command)
    }

    #[cfg(unix)]
    fn python_can_leave_the_session() -> Option<&'static str> {
        for bin in ["python3", "python"] {
            let mut command = Command::new(bin);
            command.arg("-I").arg("-B").arg("-c").arg(
                "import os,sys\nr,w=os.pipe()\npid=os.fork()\nif pid==0:\n os.close(r)\n os.setsid()\n os.write(w,b'1')\n os._exit(0)\nos.close(w)\n sys.exit(0 if os.read(r,1)==b'1' else 1)\n",
            );
            isolate_child(&mut command);
            if tool_status_ok(command) {
                return Some(bin);
            }
        }
        None
    }

    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum Detached {
        /// Print OUT/ERR, then a new session holds both pipes for 20s.
        Hold,
        /// The direct child exits; the new session prints LATE after the short rest budget.
        LateThenExit,
        /// The direct child stays until killed; the new session prints LATE after that budget.
        LateAfterKill,
    }

    #[cfg(unix)]
    impl Detached {
        fn perl(&self) -> &'static str {
            match self {
                Self::Hold => {
                    r#"$|=1; pipe(my $r, my $w) or exit 1; my $pid = fork(); exit 1 unless defined $pid; if ($pid == 0) { close $r; POSIX::setsid() or exit 1; print $w "1"; close $w; sleep 20; exit 0 } close $w; sysread($r, my $buf, 1); close $r; print STDOUT "OUT\n"; print STDERR "ERR\n"; exit 0;"#
                }
                Self::LateThenExit => {
                    r#"$|=1; pipe(my $r, my $w) or exit 1; my $pid = fork(); exit 1 unless defined $pid; if ($pid == 0) { close $r; POSIX::setsid() or exit 1; print $w "1"; close $w; select(undef, undef, undef, 0.8); print STDOUT "LATE\n"; print STDERR "LATEERR\n"; exit 0 } close $w; sysread($r, my $buf, 1); close $r; print STDOUT "OUT\n"; print STDERR "ERR\n"; exit 0;"#
                }
                Self::LateAfterKill => {
                    r#"$|=1; pipe(my $r, my $w) or exit 1; my $pid = fork(); exit 1 unless defined $pid; if ($pid == 0) { close $r; POSIX::setsid() or exit 1; print $w "1"; close $w; select(undef, undef, undef, 1.6); print STDOUT "LATE\n"; sleep 30; exit 0 } close $w; sysread($r, my $buf, 1); close $r; print STDOUT "OUT\n"; print STDERR "ERR\n"; sleep 30; exit 0;"#
                }
            }
        }

        fn python(&self) -> &'static str {
            match self {
                Self::Hold => {
                    "import os,sys\nr,w=os.pipe()\npid=os.fork()\nif pid==0:\n os.close(r)\n os.setsid()\n os.write(w,b'1')\n os.close(w)\n import time\n time.sleep(20)\n os._exit(0)\nos.close(w)\nos.read(r,1)\nos.close(r)\nsys.stdout.write('OUT\\n')\nsys.stdout.flush()\nsys.stderr.write('ERR\\n')\nsys.stderr.flush()\nos._exit(0)\n"
                }
                Self::LateThenExit => {
                    "import os,sys,time\nr,w=os.pipe()\npid=os.fork()\nif pid==0:\n os.close(r)\n os.setsid()\n os.write(w,b'1')\n os.close(w)\n time.sleep(0.8)\n sys.stdout.write('LATE\\n')\n sys.stdout.flush()\n sys.stderr.write('LATEERR\\n')\n sys.stderr.flush()\n os._exit(0)\nos.close(w)\nos.read(r,1)\nos.close(r)\nsys.stdout.write('OUT\\n')\nsys.stdout.flush()\nsys.stderr.write('ERR\\n')\nsys.stderr.flush()\nos._exit(0)\n"
                }
                Self::LateAfterKill => {
                    "import os,sys,time\nr,w=os.pipe()\npid=os.fork()\nif pid==0:\n os.close(r)\n os.setsid()\n os.write(w,b'1')\n os.close(w)\n time.sleep(1.6)\n sys.stdout.write('LATE\\n')\n sys.stdout.flush()\n time.sleep(30)\n os._exit(0)\nos.close(w)\nos.read(r,1)\nos.close(r)\nsys.stdout.write('OUT\\n')\nsys.stdout.flush()\nsys.stderr.write('ERR\\n')\nsys.stderr.flush()\ntime.sleep(30)\nos._exit(0)\n"
                }
            }
        }
    }

    #[cfg(unix)]
    fn assert_quick(started: Instant, outcome: &Outcome) {
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(4),
            "waited {elapsed:?} for a grandchild outside the process group"
        );
        assert!(
            outcome.stdout.contains("OUT"),
            "stdout {:?}",
            outcome.stdout
        );
        assert!(
            outcome.stderr.contains("ERR"),
            "stderr {:?}",
            outcome.stderr
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_limited_does_not_wait_on_a_setsid_grandchild_holding_the_pipes() {
        let Some(command) = detached_grandchild(Detached::Hold) else {
            return;
        };
        let started = Instant::now();
        let outcome = run_limited(command, Duration::from_secs(30), None).unwrap();
        assert_eq!(outcome.exit, Some(0));
        assert!(!outcome.timed_out && !outcome.stalled && !outcome.cancelled);
        assert_quick(started, &outcome);
    }

    #[cfg(unix)]
    #[test]
    fn run_watched_does_not_wait_on_a_setsid_grandchild_holding_the_pipes() {
        let Some(command) = detached_grandchild(Detached::Hold) else {
            return;
        };
        let started = Instant::now();
        let mut lines = Vec::new();
        let outcome = run_watched(command, Duration::from_secs(30), None, None, &mut |line| {
            lines.push(line.to_string());
            false
        })
        .unwrap();
        assert_eq!(outcome.exit, Some(0), "stalled={}", outcome.stalled);
        assert!(!outcome.timed_out && !outcome.stalled && !outcome.cancelled);
        assert_eq!(lines, ["OUT"]);
        assert_quick(started, &outcome);
    }

    #[cfg(unix)]
    #[test]
    fn normal_exit_keeps_a_line_that_arrives_after_the_short_rest_budget() {
        // The direct child has already exited. LATE is written 0.8s later, past the 400ms kill
        // budget and inside the 2s the open pipe is still waited on, then the pipe closes.
        let Some(command) = detached_grandchild(Detached::LateThenExit) else {
            return;
        };
        let started = Instant::now();
        let limited = run_limited(command, Duration::from_secs(10), None).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(limited.exit, Some(0));
        assert!(limited.stdout.contains("OUT"), "{}", limited.stdout);
        assert!(limited.stdout.contains("LATE"), "{}", limited.stdout);
        assert!(limited.stderr.contains("LATEERR"), "{}", limited.stderr);

        let Some(command) = detached_grandchild(Detached::LateThenExit) else {
            return;
        };
        let started = Instant::now();
        let mut lines = Vec::new();
        let watched = run_watched(command, Duration::from_secs(10), None, None, &mut |line| {
            lines.push(line.to_string());
            false
        })
        .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(watched.exit, Some(0));
        assert!(watched.stdout.contains("LATE"), "{}", watched.stdout);
        assert!(lines.iter().any(|line| line == "LATE"), "{lines:?}");
        assert!(watched.stderr.contains("LATEERR"), "{}", watched.stderr);
    }

    #[cfg(unix)]
    #[test]
    fn killed_run_keeps_the_short_rest_budget() {
        // LATE is printed about 1.6s after start: after the 400ms post-kill copy, and before the
        // 2s pipe bound. A normal-exit grace would still be copying and would take the line.
        let Some(command) = detached_grandchild(Detached::LateAfterKill) else {
            return;
        };
        let started = Instant::now();
        let mut lines = Vec::new();
        let outcome = run_watched(
            command,
            Duration::from_millis(500),
            None,
            None,
            &mut |line| {
                lines.push(line.to_string());
                false
            },
        )
        .unwrap();
        let elapsed = started.elapsed();
        assert!(outcome.timed_out, "stalled={}", outcome.stalled);
        assert!(!outcome.stalled && !outcome.cancelled && outcome.exit.is_none());
        assert!(outcome.stdout.contains("OUT"), "{}", outcome.stdout);
        assert!(
            !outcome.stdout.contains("LATE"),
            "copied a line after the kill budget: {}",
            outcome.stdout
        );
        assert!(!lines.iter().any(|line| line.contains("LATE")), "{lines:?}");
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    }

    #[test]
    fn collected_keeps_newest_bytes_with_slack_and_trims_on_take() {
        let collected = Collected::new();
        assert!(collected.append(&vec![b'a'; STDOUT_CAP]));
        assert!(collected.append(b"hello"));
        assert_eq!(lock_collect(&collected.lock).raw.len(), STDOUT_CAP + 5);

        let mut extra = vec![b'z'; STDOUT_SLACK];
        extra.extend_from_slice(b"TAIL");
        assert!(collected.append(&extra));
        {
            let guard = lock_collect(&collected.lock);
            assert_eq!(guard.raw.len(), STDOUT_CAP);
            assert_eq!(guard.raw[0], b'z');
            assert!(guard.raw.ends_with(b"TAIL"));
        }

        // Still inside the slack: `take_until` trims to the cap without splitting UTF-8.
        let shared = Arc::new(Collected::new());
        assert!(shared.append("你".as_bytes()));
        assert!(shared.append(&vec![b'b'; STDOUT_CAP - 1]));
        assert_eq!(lock_collect(&shared.lock).raw.len(), STDOUT_CAP + 2);
        shared.finish();
        let collecting = Collecting {
            shared,
            thread: std::thread::spawn(|| {}),
        };
        let out = collecting.take_until(Instant::now() + Duration::from_secs(1));
        assert_eq!(out.len(), STDOUT_CAP - 1);
        assert!(out.bytes().all(|b| b == b'b'));
    }

    #[test]
    fn line_bus_counts_overhead_per_line_and_allows_one_oversized_line() {
        let bus = Arc::new(LineBus::new());
        let fit = STDOUT_CAP / LINE_OVERHEAD;
        for _ in 0..fit {
            assert!(bus.push(Vec::new()));
        }
        assert_eq!(lock_bus(&bus.lock).bytes, fit * LINE_OVERHEAD);

        let pushing = Arc::clone(&bus);
        let handle = std::thread::spawn(move || pushing.push(Vec::new()));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !bus.line_is_staged() {
            assert!(Instant::now() < deadline, "empty-line flood did not block");
            std::thread::sleep(Duration::from_millis(1));
        }

        assert!(matches!(bus.pop(None), Popped::Line(l) if l.is_empty()));
        assert!(handle.join().unwrap());
        while matches!(bus.pop(None), Popped::Line(_)) {}
        assert_eq!(lock_bus(&bus.lock).bytes, 0);

        // One single oversized line still passes when the queue is empty.
        assert!(bus.push(vec![b'x'; STDOUT_CAP + 1]));
        assert_eq!(lock_bus(&bus.lock).bytes, STDOUT_CAP + 1 + LINE_OVERHEAD);
        assert!(matches!(bus.pop(None), Popped::Line(l) if l.len() == STDOUT_CAP + 1));
        assert_eq!(lock_bus(&bus.lock).bytes, 0);

        // `finish_partial` also counts overhead and lets one oversized partial pass.
        let mut big = vec![b'y'; STDOUT_CAP + 1];
        bus.finish_partial(&mut big);
        assert_eq!(lock_bus(&bus.lock).bytes, STDOUT_CAP + 1 + LINE_OVERHEAD);
        assert!(matches!(bus.pop(None), Popped::Line(l) if l.len() == STDOUT_CAP + 1));
        assert_eq!(lock_bus(&bus.lock).bytes, 0);
    }

    #[test]
    fn line_cap_steps_back_for_utf8_and_cuts_invalid_bytes_at_cap() {
        for ch in ["é", "你", "👋"] {
            let bus = LineBus::new();
            let mut buf = vec![b'a'; LINE_CAP - 1];
            buf.extend_from_slice(ch.as_bytes());
            buf.extend_from_slice(b"Z\n");
            let mut scanned = 0usize;
            assert!(flush_ready(&mut buf, &bus, &mut scanned));
            match (bus.pop(None), bus.pop(None)) {
                (Popped::Line(first), Popped::Line(second)) => {
                    assert_eq!(first.len(), LINE_CAP - 1);
                    let mut expected = ch.as_bytes().to_vec();
                    expected.extend_from_slice(b"Z\n");
                    assert_eq!(second, expected);
                    assert!(std::str::from_utf8(&second).is_ok());
                }
                _ => panic!("expected split lines for {ch}"),
            }
        }

        // Across an 8 KiB chunk boundary in `read_stdout_lines`, `buf.len() == LINE_CAP`.
        let mut data = vec![b'a'; LINE_CAP - 1];
        data.extend_from_slice("👋\n".as_bytes());
        let (bus, handle) = finished_reader_owned(data);
        match (bus.pop(None), bus.pop(None)) {
            (Popped::Line(first), Popped::Line(second)) => {
                assert_eq!(first.len(), LINE_CAP - 1);
                assert_eq!(second, "👋\n".as_bytes());
            }
            _ => panic!("expected whole emoji on second line"),
        }
        let _ = handle.join();

        // Invalid bytes are cut straight at LINE_CAP.
        for bad in [
            vec![0xFF, 0xFE, 0xFD, 0xFC],
            vec![0x80, 0x80, 0x80, 0x80],
            vec![0xF0, 0x9F, b'x', b'y'],
        ] {
            let bus = LineBus::new();
            let mut buf = vec![b'a'; LINE_CAP - 1];
            buf.extend_from_slice(&bad);
            buf.push(b'\n');
            let mut scanned = 0usize;
            assert!(flush_ready(&mut buf, &bus, &mut scanned));
            match (bus.pop(None), bus.pop(None)) {
                (Popped::Line(first), Popped::Line(second)) => {
                    assert_eq!(first.len(), LINE_CAP);
                    assert_eq!(&second[..3], &bad[1..]);
                }
                _ => panic!("expected raw cut for invalid bytes {bad:?}"),
            }
        }

        // Overlong prefix at the very end of the buffer is invalid and cuts at LINE_CAP.
        let bus = LineBus::new();
        let mut buf = vec![b'a'; LINE_CAP - 2];
        buf.extend_from_slice(&[0xF0, 0x80]);
        let mut scanned = 0usize;
        assert!(flush_ready(&mut buf, &bus, &mut scanned));
        match bus.pop(None) {
            Popped::Line(first) => assert_eq!(first.len(), LINE_CAP),
            _ => panic!("expected raw cut for overlong prefix"),
        }
    }

    fn finished_reader_owned(bytes: Vec<u8>) -> (Arc<LineBus>, std::thread::JoinHandle<()>) {
        let bus = Arc::new(LineBus::new());
        let reading = Arc::clone(&bus);
        let handle = std::thread::spawn(move || {
            read_stdout_lines(std::io::Cursor::new(bytes), &reading);
            reading.close();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handle.is_finished() {
            assert!(Instant::now() < deadline, "reader did not finish");
            std::thread::sleep(Duration::from_millis(1));
        }
        (bus, handle)
    }

    #[cfg(unix)]
    #[test]
    fn live_group_kills_on_drop_only_when_armed() {
        let mut child = spawn_grouped(sh("sleep 10")).unwrap();
        let pid = child.id();
        let mut group = LiveGroup::new(pid);
        assert!(LIVE_GROUPS.lock().unwrap().contains(&pid));
        group.disarm();
        drop(group);
        assert!(!LIVE_GROUPS.lock().unwrap().contains(&pid));
        assert!(child.try_wait().unwrap().is_none());

        let group = LiveGroup::new(pid);
        drop(group);
        assert!(!LIVE_GROUPS.lock().unwrap().contains(&pid));
        let status = child.wait().unwrap();
        assert!(!status.success());
    }

    #[cfg(unix)]
    #[test]
    fn panic_in_on_line_kills_the_child_process_group() {
        let mut grandchild: Option<i32> = None;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = run_watched(
                sh("sleep 10 & echo $!; wait"),
                Duration::from_secs(10),
                None,
                None,
                &mut |line| {
                    grandchild = line.trim().parse::<i32>().ok();
                    panic!("boom");
                },
            );
        }));
        assert!(res.is_err());
        let pid = grandchild.expect("child printed grandchild pid");
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            // SAFETY: signal 0 only checks whether the process still exists.
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "grandchild {pid} stayed alive after panic"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_child_that_stays_after_its_result_is_stopped_without_being_called_stalled() {
        let seen = Cell::new(false);
        let started = Instant::now();
        let (outcome, lingered) = run_watched_until_result(
            sh("echo done; sleep 30"),
            Duration::from_secs(20),
            Some(Duration::from_millis(100)),
            None,
            (&seen, Duration::from_millis(500), &Cell::default()),
            &mut |line| {
                seen.set(seen.get() || line == "done");
                false
            },
        )
        .unwrap();
        assert!(lingered);
        assert!(!outcome.stalled && !outcome.timed_out && !outcome.cancelled);
        assert!(started.elapsed() >= Duration::from_millis(500));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A base commit with a repository inside the project, on the branch only as a pointer.
    #[cfg(unix)]
    fn with_nested_repo(p: &Path) {
        git(p, &["init", "-q", "sub"]);
        std::fs::write(p.join("sub/f"), "1\n").unwrap();
        git(&p.join("sub"), &["add", "-A"]);
        git(&p.join("sub"), &["commit", "-q", "-m", "inner"]);
        git(p, &["add", "-A"]);
        git(p, &["commit", "-q", "-m", "add sub"]);
    }

    #[cfg(unix)]
    #[test]
    fn edits_only_inside_a_nested_repository_keep_the_worktree() {
        let (r, _repo) = run_fake_in(
            with_nested_repo,
            "git clone -q \"$(git rev-parse --git-common-dir)/../sub\" sub && echo only-copy > sub/new && echo edited",
        );
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(r.summary.contains("the edits inside sub"), "{}", r.summary);
        let path = r
            .summary
            .split("for you to look at: ")
            .nth(1)
            .and_then(|rest| rest.lines().next())
            .expect("the worktree path");
        assert!(
            Path::new(path.trim()).join("sub/new").is_file(),
            "{}",
            r.summary
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_nested_repository_without_a_commit_shows_what_git_said() {
        let (r, _repo) = run_fake_in(
            |_| {},
            "git init -q sub && echo x > sub/f && echo y > a.txt && echo edited",
        );
        assert_eq!(r.status, TaskStatus::Failed, "{}", r.summary);
        assert!(
            r.summary.contains("does not have a commit"),
            "{}",
            r.summary
        );
        assert!(!r.summary.contains("a hook or setting"), "{}", r.summary);
    }

    fn plain_repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        std::fs::write(repo.path().join("a.txt"), "x\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "-A"],
            &["commit", "-q", "-m", "base"],
        ] {
            git(repo.path(), args);
        }
        repo
    }

    #[cfg(unix)]
    #[test]
    fn an_agents_own_branch_does_not_replace_work_already_on_ours() {
        for switch in ["-b other HEAD~1", "--detach HEAD~1"] {
            let repo = plain_repo();
            let wt = Worktree::create(repo.path()).unwrap();
            std::fs::write(wt.path.join("first.txt"), "1\n").unwrap();
            wt.checkpoint("stage 1").unwrap();
            let tip = git(&wt.path, &["rev-parse", "HEAD"]).trim().to_string();
            let before = wt.branch_names();
            let mut args = vec!["checkout", "-q"];
            args.extend(switch.split(' '));
            git(&wt.path, &args);
            std::fs::write(wt.path.join("second.txt"), "2\n").unwrap();
            let settled = wt.settle(&before, &[], &tip, "stage 2");
            let left = match settled {
                Settled::LeftAside(left) => left,
                other => panic!("{other:?}"),
            };
            assert_eq!(git(&wt.path, &["rev-parse", &wt.branch]).trim(), tip);
            assert_eq!(
                git(&wt.path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
                wt.branch
            );
            assert_eq!(
                git(&wt.path, &["show", &format!("{left}:second.txt")]).trim(),
                "2"
            );
            wt.discard();
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_that_amends_on_its_adopted_branch_is_adopted_again() {
        let repo = plain_repo();
        let wt = Worktree::create(repo.path()).unwrap();
        let before = wt.branch_names();
        git(&wt.path, &["checkout", "-q", "-b", "mine"]);
        std::fs::write(wt.path.join("work.txt"), "1\n").unwrap();
        let first = wt.settle(&before, &[], &wt.base, "stage 1");
        assert_eq!(first, Settled::Adopted("mine".to_string()));
        let tip = git(&wt.path, &["rev-parse", &wt.branch]).trim().to_string();
        let before = wt.branch_names();
        let earlier = [("mine".to_string(), tip.clone())];
        git(&wt.path, &["checkout", "-q", "mine"]);
        std::fs::write(wt.path.join("work.txt"), "2\n").unwrap();
        git(&wt.path, &["add", "-A"]);
        git(&wt.path, &["commit", "-q", "--amend", "-m", "amended"]);
        let settled = wt.settle(&before, &earlier, &tip, "stage 2");
        assert_eq!(settled, Settled::Adopted("mine".to_string()));
        assert_eq!(
            git(&wt.path, &["show", &format!("{}:work.txt", wt.branch)]).trim(),
            "2"
        );
        wt.discard();
    }

    #[cfg(unix)]
    #[test]
    fn a_new_branch_on_older_code_with_no_change_is_not_taken_as_its_work() {
        let repo = plain_repo();
        let wt = Worktree::create(repo.path()).unwrap();
        std::fs::write(wt.path.join("first.txt"), "1\n").unwrap();
        wt.checkpoint("stage 1").unwrap();
        let tip = git(&wt.path, &["rev-parse", "HEAD"]).trim().to_string();
        let before = wt.branch_names();
        git(&wt.path, &["checkout", "-q", "-b", "look", &wt.base]);
        let settled = wt.settle(&before, &[], &tip, "stage 2");
        assert_eq!(settled, Settled::Ours);
        assert_eq!(
            git(&wt.path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            wt.branch
        );
        assert!(wt.path.join("first.txt").is_file());
        wt.discard();
    }

    #[cfg(unix)]
    #[test]
    fn files_ignored_only_on_a_left_aside_branch_are_removed() {
        for ignored in [true, false] {
            let repo = plain_repo();
            let wt = Worktree::create(repo.path()).unwrap();
            std::fs::write(wt.path.join("first.txt"), "1\n").unwrap();
            wt.checkpoint("stage 1").unwrap();
            let tip = git(&wt.path, &["rev-parse", "HEAD"]).trim().to_string();
            let before = wt.branch_names();
            git(&wt.path, &["checkout", "-q", "-b", "other", &wt.base]);
            std::fs::write(wt.path.join("second.txt"), "2\n").unwrap();
            if ignored {
                std::fs::write(wt.path.join(".gitignore"), ".env\n").unwrap();
                std::fs::write(wt.path.join(".env"), "secret\n").unwrap();
            }
            let settled = wt.settle(&before, &[], &tip, "stage 2");
            assert_eq!(settled, Settled::LeftAside("other".to_string()));
            assert!(!wt.path.join(".env").exists());
            assert_eq!(wt.cleaned_ignored.load(Ordering::SeqCst), ignored);
            assert!(wt.uncommitted_lines().is_empty());
            wt.discard();
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_index_lock_left_by_a_killed_commit_does_not_stop_the_checkpoint() {
        let (r, _repo) = run_fake_in(
            |_| {},
            "echo y > a.txt && : > \"$(git rev-parse --git-path index.lock)\" && echo edited",
        );
        assert_eq!(r.status, TaskStatus::Done, "{}", r.summary);
        assert!(r.summary.contains("a.txt | 2 +-"), "{}", r.summary);
    }

    #[cfg(unix)]
    #[test]
    fn a_git_step_that_does_not_finish_says_so_and_blames_no_hook() {
        let repo = plain_repo();
        let why = git_or_why(
            repo.path(),
            "commit",
            &["-c", "alias.wait=!sleep 30", "wait"],
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert_eq!(why, "git commit did not finish within 1 s");
        assert_eq!(commit_failure(&why), why);
    }

    #[test]
    fn a_checkpoint_in_a_sparse_checkout_takes_files_outside_the_cone_and_deletes_none() {
        let repo = plain_repo();
        for dir in ["in", "out"] {
            std::fs::create_dir(repo.path().join(dir)).unwrap();
            std::fs::write(repo.path().join(dir).join("old.txt"), "o\n").unwrap();
        }
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "dirs"]);
        let wt = Worktree::create(repo.path()).unwrap();
        git(&wt.path, &["sparse-checkout", "set", "--cone", "in"]);
        assert!(!wt.path.join("out/old.txt").exists());
        std::fs::create_dir_all(wt.path.join("out")).unwrap();
        std::fs::write(wt.path.join("out/new.txt"), "n\n").unwrap();
        wt.checkpoint("stage").unwrap();
        let files = git(&wt.path, &["ls-tree", "-r", "--name-only", "HEAD"]);
        assert!(files.contains("out/new.txt"), "{files}");
        assert!(files.contains("out/old.txt"), "{files}");
        wt.discard();
    }

    #[test]
    fn a_restore_in_a_sparse_checkout_keeps_committed_files_outside_the_cone() {
        let repo = plain_repo();
        for dir in ["in", "out"] {
            std::fs::create_dir(repo.path().join(dir)).unwrap();
            std::fs::write(repo.path().join(dir).join("old.txt"), "o\n").unwrap();
        }
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "dirs"]);
        let wt = Worktree::create(repo.path()).unwrap();
        git(&wt.path, &["sparse-checkout", "set", "--cone", "in"]);
        std::fs::create_dir_all(wt.path.join("out")).unwrap();
        std::fs::write(wt.path.join("out/new [1] é.txt"), "n\n").unwrap();
        wt.checkpoint("stage").unwrap();
        wt.restore();
        assert!(wt.path.join("out/new [1] é.txt").exists());
        assert!(!wt.path.join("out/old.txt").exists());
        wt.discard();
    }

    #[test]
    fn a_resumed_worktree_has_the_committed_files_outside_the_sparse_cone() {
        let repo = plain_repo();
        for dir in ["in", "out"] {
            std::fs::create_dir(repo.path().join(dir)).unwrap();
            std::fs::write(repo.path().join(dir).join("old.txt"), "o\n").unwrap();
        }
        git(repo.path(), &["add", "-A"]);
        git(repo.path(), &["commit", "-q", "-m", "dirs"]);
        git(repo.path(), &["sparse-checkout", "set", "--cone", "in"]);
        let first = Worktree::create(repo.path()).unwrap();
        std::fs::create_dir_all(first.path.join("out")).unwrap();
        std::fs::write(first.path.join("out/new.txt"), "n\n").unwrap();
        first.checkpoint("stage").unwrap();
        let start = git(&first.path, &["rev-parse", "HEAD"]).trim().to_string();
        let next =
            Worktree::create_from_with_cancel(repo.path(), &start, &first.base, None).unwrap();
        assert!(next.path.join("out/new.txt").exists());
        // An older git gives a new worktree the whole tree; a newer one, the cone, and then
        // only what was committed here is added to it.
        let whole = first.path.join("out/old.txt").exists();
        assert_eq!(next.path.join("out/old.txt").exists(), whole);
        next.discard();
        first.discard();
    }

    #[test]
    fn worktrees_go_to_a_lasting_place_outside_the_repository() {
        let (data, home) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let repo = plain_repo();
        let os = |p: &Path| Some(p.as_os_str().to_os_string());
        let made = lasting_parent(os(data.path()), os(home.path()), repo.path()).unwrap();
        assert_eq!(made, data.path().join("relay-worktrees"));
        assert!(made.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&made).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let made = lasting_parent(Some(OsString::new()), os(home.path()), repo.path()).unwrap();
        assert_eq!(made, home.path().join("pipishrimp-relay-worktrees"));
        assert_eq!(lasting_parent(None, None, repo.path()), None);
        assert_eq!(lasting_parent(None, os(repo.path()), repo.path()), None);
        assert!(!repo.path().join("pipishrimp-relay-worktrees").exists());
        // A file where a directory has to be: it cannot be made.
        let file = data.path().join("file");
        std::fs::write(&file, "").unwrap();
        assert_eq!(lasting_parent(os(&file), None, repo.path()), None);
    }

    #[test]
    fn sparse_add_is_known_from_git_2_34() {
        assert!(!knows_sparse_add("git version 2.33.1\n"));
        assert!(knows_sparse_add("git version 2.34.1\n"));
        assert!(knows_sparse_add("git version 2.54.0 (Apple Git-157)\n"));
        assert!(knows_sparse_add("git version 3.0.0\n"));
        assert!(!knows_sparse_add("nonsense"));
    }

    #[test]
    fn new_files_are_seen_when_the_config_hides_untracked_ones() {
        let repo = plain_repo();
        git(repo.path(), &["config", "status.showUntrackedFiles", "no"]);
        let wt = Worktree::create(repo.path()).unwrap();
        std::fs::write(wt.path.join("new.txt"), "n\n").unwrap();
        assert_eq!(wt.uncommitted_lines(), ["?? new.txt"]);
        wt.discard();
    }

    #[test]
    fn a_nested_repository_a_check_made_is_removed_and_the_agents_stays() {
        let repo = plain_repo();
        let wt = Worktree::create(repo.path()).unwrap();
        git(&wt.path, &["init", "-q", "agents"]);
        let before = wt.untracked_paths();
        git(&wt.path, &["init", "-q", "checks"]);
        wt.restore_after_check(&before);
        assert!(wt.path.join("agents").exists());
        assert!(!wt.path.join("checks").exists());
        wt.restore_all();
        assert!(!wt.path.join("agents").exists());
        wt.discard();
    }

    #[cfg(unix)]
    #[test]
    fn a_worktree_add_that_raced_another_is_tried_again() {
        use std::os::unix::fs::PermissionsExt;
        let repo = plain_repo();
        let marker = repo.path().join(".git/raced");
        let hook = repo.path().join(".git/hooks/post-checkout");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\n[ -e '{m}' ] && exit 0\ntouch '{m}'\n\
                 echo 'fatal: failed to read .git/worktrees/x/commondir' >&2\nexit 1\n",
                m = marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let wt = Worktree::create(repo.path()).unwrap();
        assert!(marker.exists() && wt.path.join("a.txt").exists());
        assert_eq!(
            git(repo.path(), &["branch", "--list", "relay/*"])
                .lines()
                .count(),
            1
        );
        wt.discard();
    }

    #[test]
    fn an_unreadable_other_worktree_leaves_no_branch_behind() {
        let repo = plain_repo();
        let other = repo.path().join(".git/worktrees/w1");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("commondir"), "").unwrap();
        // Git skips an entry that has no `gitdir`.
        let gitdir = repo.path().join("w1/.git");
        std::fs::write(other.join("gitdir"), format!("{}\n", gitdir.display())).unwrap();
        assert!(Worktree::create(repo.path()).is_err());
        let refs = git(
            repo.path(),
            &["for-each-ref", "--format=%(refname)", "refs/heads/relay/"],
        );
        assert_eq!(refs, "");
    }

    #[cfg(unix)]
    #[test]
    fn making_a_worktree_does_not_rewrite_the_users_index() {
        let repo = plain_repo();
        // Same content, another time: a `git status` that may lock would rewrite the index.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(repo.path().join("a.txt"))
            .unwrap();
        file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        let index = repo.path().join(".git/index");
        let before = std::fs::read(&index).unwrap();
        let wt = Worktree::create(repo.path()).unwrap();
        assert_eq!(std::fs::read(&index).unwrap(), before);
        wt.discard();
    }

    #[test]
    fn worktree_create_from_works_on_bare_repository() {
        let src = tempfile::tempdir().unwrap();
        std::fs::write(src.path().join("a.txt"), "hello\n").unwrap();
        git(src.path(), &["init", "-q"]);
        git(src.path(), &["add", "-A"]);
        git(src.path(), &["commit", "-q", "-m", "base"]);
        let sha = git(src.path(), &["rev-parse", "HEAD"]).trim().to_string();

        let bare_parent = tempfile::tempdir().unwrap();
        let bare = bare_parent.path().join("repo.git");
        git(
            bare_parent.path(),
            &[
                "clone",
                "-q",
                "--bare",
                &src.path().to_string_lossy(),
                &bare.to_string_lossy(),
            ],
        );

        let wt = Worktree::create_from_with_cancel(&bare, &sha, &sha, None).unwrap();
        assert_eq!(wt.user_uncommitted, 0);
        assert_eq!(
            std::fs::read_to_string(wt.path.join("a.txt")).unwrap(),
            "hello\n"
        );
        let _ = std::fs::remove_dir_all(&wt.path);
    }

    #[test]
    fn create_distinguishes_missing_repo_from_no_commit() {
        let plain = tempfile::tempdir().unwrap();
        let expected_not_repo = format!(
            "{} is not in a git repository (other agents work in a git worktree, so relay needs one)",
            plain.path().display()
        );
        assert_eq!(
            Worktree::create(plain.path()).err().unwrap(),
            expected_not_repo
        );
        assert_eq!(
            Worktree::create_from_with_cancel(plain.path(), "deadbeef", "deadbeef", None)
                .err()
                .unwrap(),
            expected_not_repo
        );

        let empty = tempfile::tempdir().unwrap();
        git(empty.path(), &["init", "-q"]);
        let expected_no_commit = format!(
            "the repository in {} has no commit yet; commit the files first (other agents start from the last commit)",
            empty.path().display()
        );
        assert_eq!(
            Worktree::create(empty.path()).err().unwrap(),
            expected_no_commit
        );
        assert_eq!(
            Worktree::create_from_with_cancel(empty.path(), "", "", None)
                .err()
                .unwrap(),
            expected_no_commit
        );
    }

    #[cfg(unix)]
    #[test]
    fn descendant_groups_collects_nested_sessions_and_skips_relay_and_system_groups() {
        let ps = "\
    1     0     1
  100    50   100
  101   100   100
  102   101   200
  103   102   201
  104   100     0
  105   100     1
  106   100   999
  300    50   300
  301   300   301
";
        assert_eq!(descendant_groups(100, ps, 999), vec![200, 201]);
        assert!(descendant_groups(1, ps, 999).is_empty());
        assert!(descendant_groups(0, ps, 999).is_empty());
        // The leader has ended; a wrapper in its group is left.
        let ps = "101 1 100\n102 101 200\n103 1 300\n";
        assert_eq!(descendant_groups(100, ps, 999), vec![200]);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_in_a_group_of_its_own_ends_with_the_child() {
        // `set -m` gives a background command its own process group.
        for (script, limit) in [
            ("set -m; sleep 300 & echo $! >pid; wait", 2),
            (
                "bash -c 'set -m; sleep 300 & echo $! >pid; wait' & until [ -s pid ]; do sleep 0.1; done",
                20,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut command = Command::new("bash");
            command.args(["-c", script]).current_dir(dir.path());
            let outcome = run_limited(command, Duration::from_secs(limit), None).unwrap();
            assert_eq!(outcome.timed_out, limit == 2, "{script}");
            let pid = std::fs::read_to_string(dir.path().join("pid")).unwrap();
            let left = || {
                let out = Command::new("ps")
                    .args(["-o", "stat=", "-p", pid.trim()])
                    .output()
                    .unwrap();
                let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
                !stat.is_empty() && !stat.starts_with('Z')
            };
            let since = Instant::now();
            while left() && since.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert!(!left(), "{script}: sleep {pid} still runs");
        }
    }

    #[test]
    fn settle_dirty_retry_and_still_being_written_reason() {
        let lines = vec![
            " M a.rs".to_string(),
            "?? b.rs".to_string(),
            " M c.rs".to_string(),
            " M d.rs".to_string(),
        ];
        let mut checks = 0;
        let mut commits = 0;
        let err = finish_dirty_commit(
            lines.clone(),
            Duration::ZERO,
            Duration::ZERO,
            || {
                checks += 1;
                lines.clone()
            },
            || {
                commits += 1;
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(commits, 1);
        assert_eq!(checks, 1);
        assert_eq!(err, "a.rs, b.rs, c.rs are still being written");
        assert_eq!(commit_failure(&err), err);

        // Cleared during the second commit.
        let committed = std::cell::Cell::new(false);
        let ok = finish_dirty_commit(
            vec![" M a.rs".to_string()],
            Duration::ZERO,
            Duration::ZERO,
            || {
                if committed.get() {
                    Vec::new()
                } else {
                    vec![" M a.rs".to_string()]
                }
            },
            || {
                committed.set(true);
                Ok(())
            },
        );
        assert!(ok.is_ok());
        assert!(committed.get());
    }

    #[test]
    fn branch_it_made_matches_exact_checkout_destination() {
        let repo = plain_repo();
        let wt = Worktree::create(repo.path()).unwrap();
        let tip = git(&wt.path, &["rev-parse", "HEAD"]).trim().to_string();
        let before = wt.branch_names();

        // Another relay made feature/part-1 and committed on it.
        let other = Worktree::create(repo.path()).unwrap();
        git(&other.path, &["checkout", "-q", "-b", "feature/part-1"]);
        std::fs::write(other.path.join("p1.txt"), "1\n").unwrap();
        git(&other.path, &["add", "-A"]);
        git(&other.path, &["commit", "-q", "-m", "part 1"]);

        // This worktree checked out feature/part-10 (prefix matches feature/part-1), then went back.
        git(&wt.path, &["checkout", "-q", "-b", "feature/part-10"]);
        std::fs::write(wt.path.join("p10.txt"), "10\n").unwrap();
        git(&wt.path, &["add", "-A"]);
        git(&wt.path, &["commit", "-q", "-m", "part 10"]);
        git(&wt.path, &["checkout", "-q", &wt.branch]);

        assert_eq!(
            wt.branch_it_made(&before, &[], &tip).as_deref(),
            Some("feature/part-10")
        );

        let log = "checkout: moving from main to feature/part-10\n\
                   commit: move something to feature/part-1\n\
                   rebase (finish): returning to refs/heads/feature/part-1";
        let dests = checkout_destinations(log);
        assert!(dests.contains("feature/part-10"));
        assert!(!dests.contains("feature/part-1"));

        other.discard();
        wt.discard();
    }

    #[test]
    fn codex_is_relayable_with_model_and_newline_for_leading_dash() {
        let claude_at = KNOWN.iter().position(|a| a.binary == "claude").unwrap();
        assert_eq!(KNOWN[claude_at + 1].binary, "codex");
        let codex = known("codex").unwrap();
        assert_eq!(codex.name, "Codex");
        assert_eq!(codex.headless, "codex exec <prompt>");
        assert_eq!(codex.acp, None);
        assert_eq!(codex.models, None);
        assert_eq!(codex.stream_args, Some(&["--json"][..]));
        assert_eq!(codex.model_flag, Some("--model"));
        assert_eq!(
            unattended_argv_with_model(codex, "fix the tests", None),
            ["exec", "--sandbox", "workspace-write", "fix the tests"]
        );
        assert_eq!(
            unattended_argv_with_model(codex, "fix the tests", Some("gpt-5")),
            [
                "exec",
                "--sandbox",
                "workspace-write",
                "fix the tests",
                "--model",
                "gpt-5",
            ]
        );
        let dashed = unattended_argv(codex, "--version please");
        assert_eq!(
            dashed,
            ["exec", "--sandbox", "workspace-write", "\n--version please"]
        );
    }

    #[test]
    fn unattended_argv_replaces_nul_and_control_chars_keeping_newline_and_tab() {
        let claude = known("claude").unwrap();
        let argv = unattended_argv(claude, "a\0b\x07c\x1bd\ne\tf\x7f");
        assert!(argv.contains(&"a b c d\ne\tf ".to_string()), "{argv:?}");
        let dashed = unattended_argv(claude, "-p\0ok");
        assert!(dashed.contains(&" -p ok".to_string()), "{dashed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn restore_never_removes_recorded_links() {
        let target = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("x"), "ok").unwrap();
        let repo = plain_repo();
        let wt = Worktree::create(repo.path()).unwrap();
        std::os::unix::fs::symlink(target.path(), wt.path.join("deps")).unwrap();
        wt.record_link("deps");
        std::fs::create_dir_all(wt.path.join("sub")).unwrap();
        std::os::unix::fs::symlink(target.path(), wt.path.join("sub/venv")).unwrap();
        wt.record_link("sub/venv");
        std::fs::write(wt.path.join("junk.txt"), "j").unwrap();

        wt.restore_after_check(&[]);
        assert!(wt.path.join("deps").symlink_metadata().is_ok());
        assert!(wt.path.join("sub/venv").symlink_metadata().is_ok());
        assert!(!wt.path.join("junk.txt").exists());

        std::fs::write(wt.path.join("junk2.txt"), "j").unwrap();
        wt.restore_all();
        assert!(wt.path.join("deps").symlink_metadata().is_ok());
        assert!(wt.path.join("sub/venv").symlink_metadata().is_ok());
        assert!(!wt.path.join("junk2.txt").exists());
        assert!(wt.is_link("deps/"));
        assert!(wt.is_link("deps/x"));
        assert!(!wt.is_link("deps2"));
        wt.discard();
    }
}
