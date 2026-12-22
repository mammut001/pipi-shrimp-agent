use crate::models::ToolExecutionStatus;
use crate::tools::login_path::{keep_parent_path, PARENT_PATH_VAR};
use crate::tools::memory_guard;
use crate::utils::{AppError, AppResult};
use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::io::Read;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug)]
struct ManagedProcess {
    child: Option<Child>,
    /// Pipes are drained while the child runs: a reader that only starts after exit
    /// deadlocks any command that writes more than the pipe buffer (~64 KB).
    stdout: Option<Drain>,
    stderr: Option<Drain>,
    cancel_requested: bool,
    timed_out: bool,
    /// Set when the memory watchdog stopped the command; holds the reason shown to the model.
    memory_stopped: Option<String>,
}

type SharedManagedProcess = Arc<Mutex<ManagedProcess>>;

#[derive(Default)]
struct ManagerState {
    processes: HashMap<String, SharedManagedProcess>,
    /// Pre-cancelled IDs so a cancel arriving before `spawn_managed_command` registers the child
    /// stops it from spawning (or kills it right after registration).
    cancelled: HashMap<String, Instant>,
}

#[derive(Default)]
struct ProcessManager {
    state: Mutex<ManagerState>,
}

#[derive(Debug)]
pub(crate) enum SpawnError {
    Cancelled,
    Io(std::io::Error),
}

const PRE_CANCEL_TTL: Duration = Duration::from_secs(60);

fn prune_expired_cancellations(cancelled: &mut HashMap<String, Instant>) {
    cancelled.retain(|_, at| at.elapsed() < PRE_CANCEL_TTL);
}

pub struct ManagedProcessHandle {
    pub execution_id: String,
    process: SharedManagedProcess,
}

pub struct ManagedProcessOutput {
    pub output: Output,
    pub status: ToolExecutionStatus,
    /// Why the memory watchdog stopped the command, if it did.
    pub memory_stopped: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelToolExecutionResponse {
    pub execution_id: String,
    pub cancelled: bool,
    pub status: String,
    pub message: String,
}

static PROCESS_MANAGER: Lazy<ProcessManager> = Lazy::new(ProcessManager::default);

fn next_execution_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[cfg(unix)]
fn prepare_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    unsafe {
        command.pre_exec(|| {
            // A new session: the child leads its own process group (pgid == pid, what group
            // kills and the memory watchdog use) and has no controlling terminal, so a
            // prompt on /dev/tty fails at once instead of stopping it until the timeout.
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn prepare_command(_command: &mut Command) {}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    let pgid = -(pid as i32);
    unsafe {
        libc::kill(pgid, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(100));
    unsafe {
        libc::kill(pgid, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_process_group(pid: u32) {
    // `/T` terminates the whole process tree so children do not outlive the shell wrapper.
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .output();
}

#[cfg(not(any(unix, windows)))]
fn kill_process_group(_pid: u32) {}

fn kill_managed_process(process: &mut ManagedProcess) {
    let Some(child) = process.child.as_mut() else {
        return;
    };

    if child.try_wait().ok().flatten().is_some() {
        return;
    }

    let pid = child.id();
    if pid > 0 {
        kill_process_group(pid);
    }
    let _ = child.kill();
}

/// Reads a pipe on its own thread into a shared buffer.
#[derive(Debug)]
struct Drain {
    /// `None` once collected: a background process may keep the pipe open for good, and its
    /// later output must not pile up in memory.
    buf: Arc<Mutex<Option<Bounded>>>,
    reader: JoinHandle<()>,
}

/// Bytes kept from the start and from the end of a pipe's output: a command that prints without
/// end (`yes`, a log loop, `cat` of a huge file) must not fill memory. What lies between is
/// counted and replaced by a note.
const KEEP_EACH_END: usize = 1 << 20;

#[derive(Debug, Default)]
struct Bounded {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    dropped: u64,
}

impl Bounded {
    fn push(&mut self, mut bytes: &[u8]) {
        if self.head.len() < KEEP_EACH_END {
            let n = (KEEP_EACH_END - self.head.len()).min(bytes.len());
            self.head.extend_from_slice(&bytes[..n]);
            bytes = &bytes[n..];
        }
        self.tail.extend(bytes.iter().copied());
        let over = self.tail.len().saturating_sub(KEEP_EACH_END);
        if over > 0 {
            self.tail.drain(..over);
            self.dropped += over as u64;
        }
    }

    fn into_bytes(self) -> Vec<u8> {
        // The note comes first: the result is cut down further (start and end are kept), and a
        // note in the middle would go with the cut.
        let mut out = Vec::new();
        if self.dropped > 0 {
            out.extend_from_slice(
                format!(
                    "[{} bytes of output in the middle were left out; the start and the end follow]\n",
                    self.dropped
                )
                .as_bytes(),
            );
        }
        out.extend(self.head);
        out.extend(self.tail);
        out
    }
}

fn drain<R: Read + Send + 'static>(mut pipe: R) -> Drain {
    let buf = Arc::new(Mutex::new(Some(Bounded::default())));
    let sink = Arc::clone(&buf);
    let reader = std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if let Some(buf) = sink.lock().expect("drain buffer poisoned").as_mut() {
                buf.push(&chunk[..n]);
            }
        }
    });
    Drain { buf, reader }
}

/// How long after the child exits to keep waiting for its pipes to close. Normally they close
/// with it; a background process (`server &`) that inherited them would otherwise hold the
/// call until it ends too.
const PIPE_GRACE: Duration = Duration::from_millis(500);

impl Drain {
    fn collect(self, deadline: Instant) -> Vec<u8> {
        while !self.reader.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.buf
            .lock()
            .expect("drain buffer poisoned")
            .take()
            .map(Bounded::into_bytes)
            .unwrap_or_default()
    }
}

/// Reap the child and collect what its pipes held.
fn collect_output(process: &mut ManagedProcess) -> AppResult<Output> {
    let mut child = process.child.take().ok_or_else(|| {
        AppError::ProcessError("Managed process handle lost its child process".to_string())
    })?;
    let status = child
        .wait()
        .map_err(|e| AppError::ProcessError(e.to_string()))?;
    let deadline = Instant::now() + PIPE_GRACE;
    let read = |d: Option<Drain>| d.map(|d| d.collect(deadline)).unwrap_or_default();
    Ok(Output {
        status,
        stdout: read(process.stdout.take()),
        stderr: read(process.stderr.take()),
    })
}

impl ProcessManager {
    fn is_cancelled(&self, execution_id: &str) -> bool {
        let mut state = self.state.lock().expect("process manager poisoned");
        prune_expired_cancellations(&mut state.cancelled);
        state.cancelled.contains_key(execution_id)
    }

    fn insert(&self, execution_id: String, mut child: Child) -> ManagedProcessHandle {
        let stdout = child.stdout.take().map(drain);
        let stderr = child.stderr.take().map(drain);
        let process = Arc::new(Mutex::new(ManagedProcess {
            child: Some(child),
            stdout,
            stderr,
            cancel_requested: false,
            timed_out: false,
            memory_stopped: None,
        }));

        // Register and check pre-cancellation under one lock so no cancel can slip between them.
        let pre_cancelled = {
            let mut state = self.state.lock().expect("process manager poisoned");
            prune_expired_cancellations(&mut state.cancelled);
            state
                .processes
                .insert(execution_id.clone(), process.clone());
            state.cancelled.contains_key(&execution_id)
        };

        if pre_cancelled {
            let mut guard = process.lock().expect("process lock poisoned");
            if !guard.cancel_requested {
                guard.cancel_requested = true;
                kill_managed_process(&mut guard);
            }
        }

        ManagedProcessHandle {
            execution_id,
            process,
        }
    }

    fn remove(&self, execution_id: &str) {
        self.state
            .lock()
            .expect("process manager poisoned")
            .processes
            .remove(execution_id);
    }
}

pub fn spawn_bash_process(
    command: &str,
    cwd: &str,
    requested_execution_id: Option<&str>,
) -> AppResult<ManagedProcessHandle> {
    spawn_shell_process(
        "bash",
        &["-lc".to_string(), command.to_string()],
        Some(cwd),
        requested_execution_id,
        None,
    )
}

pub(crate) fn spawn_managed_command(
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    requested_execution_id: Option<&str>,
    extra_env: Option<&[(String, String)]>,
) -> Result<ManagedProcessHandle, SpawnError> {
    let execution_id = requested_execution_id
        .map(str::to_string)
        .unwrap_or_else(next_execution_id);
    if requested_execution_id.is_some() && PROCESS_MANAGER.is_cancelled(&execution_id) {
        return Err(SpawnError::Cancelled);
    }

    let mut child_command = Command::new(program);
    // The login shell must not reorder the PATH we were started with.
    let login = match args {
        [flag, script] if !cfg!(windows) && program == "bash" && flag == "-lc" => {
            let path = extra_env
                .and_then(|envs| envs.iter().rev().find(|(k, _)| k == "PATH"))
                .map(|(_, v)| std::ffi::OsString::from(v))
                .or_else(|| std::env::var_os("PATH"));
            keep_parent_path(script, path)
        }
        _ => None,
    };
    match login {
        Some((script, path)) => {
            child_command
                .args(["-lc", &script])
                .env(PARENT_PATH_VAR, path);
        }
        None => {
            child_command.args(args);
        }
    }
    if let Some(dir) = cwd {
        child_command.current_dir(dir);
    }
    // Python block-buffers stdout when it is a pipe, so a command stopped by its timeout would
    // report nothing of what it printed. The user's own setting, when there is one, wins.
    if std::env::var_os("PYTHONUNBUFFERED").is_none() {
        child_command.env("PYTHONUNBUFFERED", "1");
    }
    // Nobody can type a username or password into a tool command.
    if std::env::var_os("GIT_TERMINAL_PROMPT").is_none() {
        child_command.env("GIT_TERMINAL_PROMPT", "0");
    }
    if let Some(envs) = extra_env {
        for (key, value) in envs {
            child_command.env(key, value);
        }
    }
    // Never the agent's own stdin: under `serve` that is the client's protocol pipe, in the chat
    // the terminal. A command that reads input gets end-of-file instead of stealing either.
    child_command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    prepare_command(&mut child_command);

    let child = child_command.spawn().map_err(SpawnError::Io)?;

    Ok(PROCESS_MANAGER.insert(execution_id, child))
}

pub fn spawn_shell_process(
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    requested_execution_id: Option<&str>,
    extra_env: Option<&[(String, String)]>,
) -> AppResult<ManagedProcessHandle> {
    spawn_managed_command(program, args, cwd, requested_execution_id, extra_env).map_err(
        |e| match e {
            SpawnError::Cancelled => {
                AppError::ProcessError("Execution was cancelled before spawn.".to_string())
            }
            SpawnError::Io(err) => AppError::ProcessError(err.to_string()),
        },
    )
}

pub fn wait_for_managed_process(
    handle: ManagedProcessHandle,
    timeout_secs: u64,
) -> AppResult<ManagedProcessOutput> {
    wait_for_managed_process_with_machine(handle, timeout_secs, memory_guard::machine_memory)
}

/// Longest a command may be given to run (a day); a larger request is treated as this.
const MAX_TIMEOUT_SECS: u64 = 24 * 60 * 60;

/// How often the memory watchdog samples a running command.
const MEMORY_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// What the watchdog of a background command stopped since the last tool result, for the model.
static MEMORY_NOTICES: Lazy<Mutex<Vec<String>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// Reasons the watchdog stopped background processes left by earlier commands (once each).
pub fn take_memory_notices() -> Vec<String> {
    std::mem::take(&mut *MEMORY_NOTICES.lock().expect("memory notices poisoned"))
}

/// A command can leave processes behind (`python repro.py &`, `nohup ...`): its shell exits, the
/// call returns, and they keep running in the group. Keep watching them until they are gone.
fn watch_in_background(mut watch: memory_guard::Watch) {
    if !watch.alive() {
        return;
    }
    let started = Instant::now();
    std::thread::spawn(move || loop {
        // Every half second at first, then every two seconds for long-lived servers.
        let pause = if started.elapsed() < Duration::from_secs(60) {
            MEMORY_SAMPLE_INTERVAL
        } else {
            Duration::from_secs(2)
        };
        std::thread::sleep(pause);
        if !watch.alive() {
            return;
        }
        if let Some(reason) = watch.sample() {
            watch.kill_all();
            MEMORY_NOTICES
                .lock()
                .expect("memory notices poisoned")
                .push(format!(
                    "A background process started by an earlier command was stopped. {reason}"
                ));
            return;
        }
    });
}

fn wait_for_managed_process_with_machine(
    handle: ManagedProcessHandle,
    timeout_secs: u64,
    machine: fn() -> Option<memory_guard::MachineMemory>,
) -> AppResult<ManagedProcessOutput> {
    let started = Instant::now();
    // A model-supplied timeout can be any number: `Instant + Duration` panics past the clock's range.
    let deadline = started + Duration::from_secs(timeout_secs.min(MAX_TIMEOUT_SECS));
    // The command leads its own process group (see `prepare_command`).
    let pgid = handle
        .process
        .lock()
        .expect("process lock poisoned")
        .child
        .as_ref()
        .map(Child::id)
        .unwrap_or(0);
    let mut watch = memory_guard::Watch::new(pgid, machine);
    let mut next_sample = started + MEMORY_SAMPLE_INTERVAL;

    loop {
        let mut sample_due = false;
        let finished = {
            let mut process = handle.process.lock().expect("process lock poisoned");
            let child_status = match process.child.as_mut() {
                Some(child) => child.try_wait(),
                None => {
                    return Err(AppError::ProcessError(
                        "Managed process handle lost its child process".to_string(),
                    ));
                }
            };

            match child_status {
                Ok(Some(_)) => {
                    let output = collect_output(&mut process)?;
                    let status = if process.cancel_requested {
                        ToolExecutionStatus::Cancelled
                    } else if process.timed_out {
                        ToolExecutionStatus::TimedOut
                    } else if process.memory_stopped.is_some() || !output.status.success() {
                        ToolExecutionStatus::Failed
                    } else {
                        ToolExecutionStatus::Succeeded
                    };
                    Some((output, status, process.memory_stopped.clone()))
                }
                Ok(None) => {
                    let now = Instant::now();
                    if now >= deadline {
                        process.timed_out = true;
                        kill_managed_process(&mut process);
                        let output = collect_output(&mut process)?;
                        Some((output, ToolExecutionStatus::TimedOut, None))
                    } else {
                        sample_due = pgid > 0 && now >= next_sample;
                        None
                    }
                }
                Err(error) => {
                    return Err(AppError::ProcessError(error.to_string()));
                }
            }
        };

        if let Some((output, status, memory_stopped)) = finished {
            PROCESS_MANAGER.remove(&handle.execution_id);
            if memory_stopped.is_none() && pgid > 0 {
                watch_in_background(watch);
            }
            return Ok(ManagedProcessOutput {
                output,
                status,
                memory_stopped,
            });
        }

        if sample_due {
            // Sampled without the process lock: under memory pressure `ps` can take seconds, and
            // a cancel or the host's exit must not wait for it.
            if let Some(reason) = watch.sample() {
                let mut process = handle.process.lock().expect("process lock poisoned");
                let running = process
                    .child
                    .as_mut()
                    .is_some_and(|c| matches!(c.try_wait(), Ok(None)));
                if running {
                    process.memory_stopped = Some(reason);
                    kill_managed_process(&mut process);
                }
                drop(process);
                // Members that left the group go too.
                watch.kill_all();
            }
            next_sample = Instant::now() + MEMORY_SAMPLE_INTERVAL;
        }

        // Most commands and searches end within milliseconds: do not make them wait.
        let pause = if started.elapsed() < Duration::from_millis(100) {
            3
        } else {
            25
        };
        std::thread::sleep(Duration::from_millis(pause));
    }
}

/// Kill every running tool process (each in its own process group). For a host that is
/// about to exit: those groups are separate from the host's, so nothing else stops them.
pub fn kill_all() {
    let all: Vec<SharedManagedProcess> = PROCESS_MANAGER
        .state
        .lock()
        .expect("process manager poisoned")
        .processes
        .values()
        .cloned()
        .collect();
    for process in all {
        if let Ok(mut process) = process.lock() {
            kill_managed_process(&mut process);
        }
    }
}

pub fn cancel_execution(execution_id: &str) -> AppResult<CancelToolExecutionResponse> {
    let process_ref = {
        let mut state = PROCESS_MANAGER
            .state
            .lock()
            .expect("process manager poisoned");
        prune_expired_cancellations(&mut state.cancelled);
        match state.processes.get(execution_id).cloned() {
            Some(process) => process,
            None => {
                // Record the cancellation so a spawn already in flight will not run.
                state
                    .cancelled
                    .insert(execution_id.to_string(), Instant::now());
                return Ok(CancelToolExecutionResponse {
                    execution_id: execution_id.to_string(),
                    cancelled: false,
                    status: "not_found".to_string(),
                    message: "Execution was not found or has already been cleaned up.".to_string(),
                });
            }
        }
    };

    let mut process = process_ref.lock().expect("process lock poisoned");
    let child_status = match process.child.as_mut() {
        Some(child) => child
            .try_wait()
            .map_err(|e| AppError::ProcessError(e.to_string()))?,
        None => {
            PROCESS_MANAGER.remove(execution_id);
            return Ok(CancelToolExecutionResponse {
                execution_id: execution_id.to_string(),
                cancelled: false,
                status: "already_finished".to_string(),
                message: "Execution already finished before cancellation was requested."
                    .to_string(),
            });
        }
    };

    if child_status.is_some() {
        PROCESS_MANAGER.remove(execution_id);
        return Ok(CancelToolExecutionResponse {
            execution_id: execution_id.to_string(),
            cancelled: false,
            status: "already_finished".to_string(),
            message: "Execution already finished before cancellation was requested.".to_string(),
        });
    }

    process.cancel_requested = true;
    kill_managed_process(&mut process);

    Ok(CancelToolExecutionResponse {
        execution_id: execution_id.to_string(),
        cancelled: true,
        status: "cancelled".to_string(),
        message: "Cancellation signal sent to the running process.".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn unique_temp_file(label: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "pipi-shrimp-process-manager-{}-{}",
                label,
                uuid::Uuid::new_v4()
            ))
            .to_string_lossy()
            .to_string()
    }

    #[test]
    fn large_output_does_not_deadlock_the_pipe() {
        // 200 KB on stdout and 100 KB on stderr, well past the ~64 KB pipe buffer.
        let handle = spawn_bash_process(
            "head -c 200000 /dev/zero | tr '\\0' a; head -c 100000 /dev/zero | tr '\\0' b >&2",
            "/tmp",
            Some("large-output-test"),
        )
        .expect("spawn should succeed");

        let started = Instant::now();
        let output = wait_for_managed_process(handle, 20).expect("wait should finish");
        assert_eq!(output.status, ToolExecutionStatus::Succeeded);
        assert_eq!(output.output.stdout.len(), 200_000);
        assert_eq!(output.output.stderr.len(), 100_000);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_command_that_reads_stdin_gets_end_of_file_not_the_agents_input() {
        let handle = spawn_bash_process("cat; echo after", "/tmp", Some("stdin-eof-test"))
            .expect("spawn should succeed");
        let started = Instant::now();
        let output = wait_for_managed_process(handle, 20).expect("wait should finish");
        assert_eq!(String::from_utf8_lossy(&output.output.stdout), "after\n");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn background_process_holding_the_pipe_does_not_hold_the_call() {
        // `server &` keeps the inherited stdout open long after the shell has exited.
        let handle = spawn_bash_process(
            "(sleep 6; echo late) & echo started",
            "/tmp",
            Some("background-pipe-test"),
        )
        .expect("spawn should succeed");

        let started = Instant::now();
        let output = wait_for_managed_process(handle, 20).expect("wait should finish");
        assert_eq!(output.status, ToolExecutionStatus::Succeeded);
        assert_eq!(String::from_utf8_lossy(&output.output.stdout), "started\n");
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "waited {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn managed_process_can_be_cancelled() {
        let handle = spawn_bash_process("sleep 30", "/tmp", Some("cancel-test"))
            .expect("spawn should succeed");

        let cancel = cancel_execution("cancel-test").expect("cancel should succeed");
        assert!(cancel.cancelled);
        assert_eq!(cancel.status, "cancelled");

        let output = wait_for_managed_process(handle, 1).expect("wait should finish");
        assert_eq!(output.status, ToolExecutionStatus::Cancelled);
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_before_spawn_does_not_start_process() {
        let id = format!("pre-cancel-{}", uuid::Uuid::new_v4());
        let marker_path = unique_temp_file("pre-cancel-marker");
        let cancel = cancel_execution(&id).expect("cancel should record tombstone");
        assert!(!cancel.cancelled);
        assert_eq!(cancel.status, "not_found");

        let res = spawn_bash_process(
            &format!("echo ran > \"{}\"", marker_path),
            "/tmp",
            Some(&id),
        );
        assert!(res.is_err(), "pre-cancelled execution must not spawn");
        assert!(
            fs::metadata(&marker_path).is_err(),
            "marker file must not be created"
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancel_recorded_before_insert_kills_process_immediately() {
        let id = format!("race-cancel-{}", uuid::Uuid::new_v4());
        let _ = cancel_execution(&id).expect("cancel should record tombstone");

        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        prepare_command(&mut cmd);
        let child = cmd.spawn().expect("spawn sleep");

        let handle = PROCESS_MANAGER.insert(id, child);
        let started = Instant::now();
        let output = wait_for_managed_process(handle, 5).expect("wait should finish");
        assert_eq!(output.status, ToolExecutionStatus::Cancelled);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "expected immediate cancel, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn cancellation_stops_background_subprocesses() {
        let marker_path = unique_temp_file("cancel-marker");
        let command = format!("(sleep 1; echo survived > \"{}\") & wait", marker_path);
        let handle = spawn_bash_process(&command, "/tmp", Some("cancel-group-test"))
            .expect("spawn should succeed");

        cancel_execution("cancel-group-test").expect("cancel should succeed");
        let output = wait_for_managed_process(handle, 5).expect("wait should finish");
        assert_eq!(output.status, ToolExecutionStatus::Cancelled);

        std::thread::sleep(Duration::from_millis(1300));
        assert!(
            fs::metadata(&marker_path).is_err(),
            "background child should be terminated"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_login_profile_cannot_move_the_inherited_path_back() {
        let home = std::path::PathBuf::from(unique_temp_file("login-home"));
        fs::create_dir_all(&home).expect("temp home");
        // What `path_helper` or a Debian /etc/profile does, made certain.
        fs::write(home.join(".bash_profile"), "PATH=/usr/bin:/bin\n").expect("profile");
        let env = [
            ("HOME".to_string(), home.display().to_string()),
            ("PATH".to_string(), "/venv/bin:/usr/bin:/bin".to_string()),
        ];
        let script = r#"echo "$PATH"; echo "${PIPISHRIMP_PATH-unset}""#;
        let handle = spawn_shell_process(
            "bash",
            &["-lc".to_string(), script.to_string()],
            Some("/tmp"),
            None,
            Some(&env),
        )
        .expect("spawn");
        let output = wait_for_managed_process(handle, 30).expect("wait");
        let stdout = String::from_utf8_lossy(&output.output.stdout).into_owned();
        assert_eq!(
            stdout.lines().collect::<Vec<_>>(),
            ["/venv/bin:/usr/bin:/bin:/usr/bin:/bin", "unset"]
        );
        let _ = fs::remove_dir_all(&home);
    }

    #[cfg(unix)]
    #[test]
    fn what_python_printed_before_a_timeout_is_reported() {
        if !std::process::Command::new("python3")
            .arg("-V")
            .output()
            .is_ok_and(|o| o.status.success())
            || std::env::var_os("PYTHONUNBUFFERED").is_some()
        {
            return;
        }
        let command = "exec python3 -c 'import time; print(\"got this far\"); time.sleep(60)'";
        let handle = spawn_shell_process(
            "bash",
            &["-c".to_string(), command.to_string()],
            Some("/tmp"),
            Some("timeout-python-output-test"),
            None,
        )
        .unwrap();
        let result = wait_for_managed_process(handle, 3).unwrap();
        assert_eq!(result.status, ToolExecutionStatus::TimedOut);
        assert_eq!(
            String::from_utf8_lossy(&result.output.stdout).trim(),
            "got this far"
        );
    }

    #[test]
    fn a_command_runs_in_its_own_session_without_a_terminal() {
        let handle = spawn_shell_process(
            "sh",
            &["-c".to_string(), "sleep 1".to_string()],
            None,
            None,
            None,
        )
        .unwrap();
        let pid = handle.process.lock().unwrap().child.as_ref().unwrap().id() as libc::pid_t;
        let (sid, pgid) = unsafe { (libc::getsid(pid), libc::getpgid(pid)) };
        wait_for_managed_process(handle, 10).unwrap();
        assert_eq!(sid, pid, "session leader");
        assert_eq!(pgid, pid, "group leader");
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_background_process_group() {
        let marker_path = unique_temp_file("timeout-marker");
        let command = format!("(sleep 2; echo survived > \"{}\") & wait", marker_path);
        let handle = spawn_bash_process(&command, "/tmp", Some("timeout-group-test"))
            .expect("spawn should succeed");

        let output = wait_for_managed_process(handle, 1).expect("wait should finish");
        assert_eq!(output.status, ToolExecutionStatus::TimedOut);

        std::thread::sleep(Duration::from_millis(2200));
        assert!(
            fs::metadata(&marker_path).is_err(),
            "timed out child should be terminated with its process group"
        );
    }

    fn small_fake_machine() -> Option<(u64, u64)> {
        const MB: u64 = 1024 * 1024;
        // 512 MB with 64 MB left: the 600 MB hog passes 75% while the machine is short.
        Some((512 * MB, 64 * MB))
    }

    #[test]
    fn memory_watchdog_stops_a_growing_command_before_it_finishes() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: python3 is not installed");
            return;
        }
        // Grows 50 MB every 0.2 s up to 600 MB (under 1 GB), then sleeps 3 s and exits 0.
        let script = "import time\n\
            held = []\n\
            for _ in range(12):\n\
            \x20   held.append(b'x' * (50 * 1024 * 1024))\n\
            \x20   time.sleep(0.2)\n\
            time.sleep(3)\n";
        let handle = spawn_shell_process(
            "python3",
            &["-c".to_string(), script.to_string()],
            Some("/tmp"),
            Some("memory-guard-test"),
            None,
        )
        .expect("spawn should succeed");

        let started = Instant::now();
        let output = wait_for_managed_process_with_machine(handle, 20, small_fake_machine)
            .expect("wait should finish");
        assert_eq!(output.status, ToolExecutionStatus::Failed);
        let reason = output
            .memory_stopped
            .expect("watchdog should stop the command");
        assert!(
            reason.starts_with("pipishrimp stopped this command"),
            "{reason}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "stopped after {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn memory_watchdog_keeps_watching_a_command_left_in_the_background() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("skipping: python3 is not installed");
            return;
        }
        // The shell returns at once; the hog (capped at 600 MB) keeps growing in the background.
        let command = "python3 -c 'import time\nheld = []\nfor _ in range(12):\n    held.append(b\"x\" * (50 * 1024 * 1024))\n    time.sleep(0.2)\ntime.sleep(5)' >/dev/null 2>&1 &";
        let handle = spawn_bash_process(command, "/tmp", Some("memory-guard-background-test"))
            .expect("spawn should succeed");
        let output = wait_for_managed_process_with_machine(handle, 20, small_fake_machine)
            .expect("wait should finish");
        assert_eq!(output.status, ToolExecutionStatus::Succeeded);
        assert!(output.memory_stopped.is_none());
        let started = Instant::now();
        let notice = loop {
            if let Some(n) = take_memory_notices().into_iter().next() {
                break n;
            }
            assert!(
                started.elapsed() < Duration::from_secs(8),
                "the background hog was not stopped"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(
            notice.contains("A background process started by an earlier command was stopped")
                && notice.contains("pipishrimp stopped this command"),
            "{notice}"
        );
    }
}

#[cfg(test)]
mod bounded_tests {
    use super::*;

    #[test]
    fn endless_output_keeps_both_ends_and_counts_the_rest() {
        let mut b = Bounded::default();
        let chunk = vec![b'x'; 8192];
        for _ in 0..1000 {
            b.push(&chunk); // ~8 MB
        }
        b.push(b"THE END");
        let out = b.into_bytes();
        assert!(out.len() < 2 * KEEP_EACH_END + 100, "{}", out.len());
        let s = String::from_utf8_lossy(&out);
        assert!(s.starts_with('[') && s.contains("bytes of output in the middle were left out"));
        assert!(s.ends_with("THE END"));
        let mut small = Bounded::default();
        small.push(b"hello");
        assert_eq!(small.into_bytes(), b"hello");
    }
}
