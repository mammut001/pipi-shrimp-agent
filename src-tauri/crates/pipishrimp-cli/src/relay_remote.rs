//! Remote `--accept-host <HOST:PATH>` execution over system `ssh` and `git`.
//!
//! Each check pushes the commit to `refs/heads/relay-check/<run id>` on the host and checks it out
//! detached in one reusable worktree `<PATH>-relay-check`, keeping ignored build caches across
//! checks while cleaning tracked/untracked leftovers (`git reset --hard`, `git clean -fd`, never
//! `-x`). The checkout at `PATH` itself is never touched.
//!
//! The acceptance script and paths travel over stdin (never pasted unquoted into the ssh command
//! line), and stdin stays open until the command finishes, times out, or is cancelled so that
//! closing stdin triggers the remote watchdog to kill the command's process group.

use pipishrimp_core::external::{tail, Outcome};
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Options passed to `ssh` and `GIT_SSH_COMMAND` so checks never prompt or hang forever.
const SSH_OPTIONS: [&str; 8] = [
    "-o",
    "BatchMode=yes",
    "-o",
    "ConnectTimeout=15",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=4",
];

/// Pause before the single retry after an infrastructure failure.
pub const DEFAULT_RETRY_PAUSE: Duration = Duration::from_secs(2);
/// Time given to `git push` of the check commit.
const PUSH_TIMEOUT: Duration = Duration::from_secs(120);
/// Time given to the initial host reachability probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
/// Time given to best-effort ref cleanup at the end of a run.
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);
/// Grace window after closing ssh stdin so the remote watchdog can kill its process group.
const REMOTE_STOP_GRACE: Duration = Duration::from_secs(2);
/// Bound waiting for stdout/stderr readers once the local ssh child is gone.
const PIPE_WAIT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(25);
const STDOUT_CAP: usize = 16 * 1024 * 1024;
const STDOUT_SLACK: usize = STDOUT_CAP;

static NONCE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Parsed `--accept-host <HOST:PATH>` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptHost {
    pub raw: String,
    pub host: String,
    pub path: String,
}

impl AcceptHost {
    pub fn parse(spec: &str) -> Result<Self, String> {
        if spec.is_empty() {
            return Err("expected <HOST:PATH>".to_string());
        }
        if spec.contains(['\0', '\n', '\r']) {
            return Err("must not contain control characters or newlines".to_string());
        }
        let (host, path) = if spec.starts_with('[') {
            let Some(close) = spec.find("]:") else {
                return Err("expected <HOST:PATH> (missing `:` after host)".to_string());
            };
            (&spec[..=close], &spec[close + 2..])
        } else {
            let Some((h, p)) = spec.split_once(':') else {
                return Err("expected <HOST:PATH> (missing `:` separating host and path)".into());
            };
            (h, p)
        };
        if host.is_empty() {
            return Err("host is empty (expected <HOST:PATH>)".to_string());
        }
        if host.starts_with('-') {
            return Err(format!("refusing host `{host}`: must not start with `-`"));
        }
        if host.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(format!(
                "refusing host `{host}`: must not contain whitespace or control characters"
            ));
        }
        if path.is_empty() {
            return Err("remote path is empty (expected <HOST:PATH>)".to_string());
        }
        if path == "/" {
            return Err("remote path cannot be `/`".to_string());
        }
        Ok(Self {
            raw: spec.to_string(),
            host: host.to_string(),
            path: path.to_string(),
        })
    }

    /// `HOST:PATH` destination passed to `git push`.
    pub fn git_dest(&self) -> String {
        format!("{}:{}", self.host, self.path)
    }
}

/// Result of attempting a remote probe or acceptance run.
pub enum RemoteCheck {
    /// The acceptance command ran (or hit `--accept-timeout`).
    Ran(Outcome),
    /// Cancelled by Ctrl-C / SIGTERM / SIGHUP.
    Cancelled,
    /// Infrastructure error: the check could not run (ssh failure, push refused, bad PATH,
    /// non-worktree directory, lock timeout, etc.).
    Unavailable(String),
}

impl std::fmt::Debug for RemoteCheck {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ran(o) => f
                .debug_struct("Ran")
                .field("exit", &o.exit)
                .field("timed_out", &o.timed_out)
                .field("cancelled", &o.cancelled)
                .field("stalled", &o.stalled)
                .finish(),
            Self::Cancelled => f.write_str("Cancelled"),
            Self::Unavailable(msg) => f.debug_tuple("Unavailable").field(msg).finish(),
        }
    }
}

/// Branch name (without `refs/heads/`) pushed to the host for this run.
pub fn check_ref_name(branch: &str) -> String {
    format!("relay-check/{}", branch.replace('/', "-"))
}

/// POSIX single-quote escaping; safe for every character except NUL.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn next_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let seq = NONCE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}{pid:x}{seq:x}")
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Resolve `ssh` from `path_var` first (so tests can inject a fake `ssh`), then the process PATH.
fn resolve_ssh(path_var: &OsStr) -> OsString {
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join("ssh");
        if is_executable(&candidate) {
            return candidate.into_os_string();
        }
    }
    if let Some(sys_path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&sys_path) {
            let candidate = dir.join("ssh");
            if is_executable(&candidate) {
                return candidate.into_os_string();
            }
        }
    }
    OsString::from("ssh")
}

fn git_ssh_command(ssh_bin: &OsStr) -> String {
    let mut out = sh_quote(&ssh_bin.to_string_lossy());
    for opt in SSH_OPTIONS {
        out.push(' ');
        out.push_str(opt);
    }
    out
}

/// Fixed POSIX bootstrap executed on the remote host via `sh -c`.
///
/// Positional args:
/// - `$1`: mode (`probe`, `run`, `cleanup`)
/// - `$2`: per-invocation hex nonce
/// - `$3`: lock wait limit in seconds
///
/// Stdin framing (lines terminated by `\n`):
/// 1. raw PATH
/// 2. check ref name (without `refs/heads/`)
/// 3. subdirectory (may be empty)
/// 4. acceptance script lines, followed by `__PIPISHRIMP_END_<nonce>__`
///
/// Stdin stays open after the sentinel so the background watchdog receives EOF if the local ssh
/// disconnects, times out, or is interrupted, and kills the command's process group.
const REMOTE_BOOTSTRAP: &str = r#"set -u
mode="$1"
nonce="$2"
lock_wait="$3"

end_mark="__PIPISHRIMP_END_${nonce}__"
ok_mark="__PIPISHRIMP_OK_${nonce}__"
infra_mark="__PIPISHRIMP_INFRA_${nonce}__"
rc_mark="__PIPISHRIMP_RC_${nonce}__"

emit_infra() {
  printf '\n%s:%s\n' "$infra_mark" "$1"
  exit 0
}

IFS= read -r raw_path || exit 0
IFS= read -r ref_name || exit 0
IFS= read -r subdir || exit 0
script=""
got_end=0
while IFS= read -r __line; do
  if [ "$__line" = "$end_mark" ]; then
    got_end=1
    break
  fi
  script="${script}${__line}
"
done
[ "$got_end" = 1 ] || exit 0

case "$raw_path" in
  /*) repo="$raw_path" ;;
  "~")
    [ -n "${HOME:-}" ] || emit_infra "HOME is not set for relative path: $raw_path"
    repo="$HOME"
    ;;
  "~/"*)
    [ -n "${HOME:-}" ] || emit_infra "HOME is not set for relative path: $raw_path"
    repo="$HOME/${raw_path#~/}"
    ;;
  *)
    [ -n "${HOME:-}" ] || emit_infra "HOME is not set for relative path: $raw_path"
    repo="$HOME/$raw_path"
    ;;
esac
while [ "$repo" != "/" ] && [ "${repo%/}" != "$repo" ]; do
  repo="${repo%/}"
done
if [ "$repo" = "/" ] || [ -z "$repo" ]; then
  emit_infra "remote path cannot be empty or /"
fi
if [ ! -d "$repo" ]; then
  emit_infra "remote path does not exist: $repo"
fi

common_dir=$(git -C "$repo" rev-parse --git-common-dir 2>/dev/null) || emit_infra "remote path is not a git repository: $repo"
case "$common_dir" in
  /*) ;;
  *) common_dir="$repo/$common_dir" ;;
esac
common_dir=$(cd -- "$common_dir" 2>/dev/null && pwd -P) || emit_infra "cannot resolve git directory for $repo"
repo_real=$(cd -- "$repo" 2>/dev/null && pwd -P) || emit_infra "cannot resolve remote path: $repo"

wt="${repo}-relay-check"

verify_worktree() {
  if [ -L "$wt" ] || [ ! -d "$wt" ]; then
    emit_infra "$wt exists and is not a worktree of $repo"
  fi
  if [ ! -f "$wt/.git" ]; then
    emit_infra "$wt exists and is not a linked worktree of $repo"
  fi
  wt_real=$(cd -- "$wt" 2>/dev/null && pwd -P) || emit_infra "cannot resolve $wt"
  if [ "$wt_real" = "$repo_real" ]; then
    emit_infra "$wt resolves to the same directory as $repo"
  fi
  wt_common=$(git -C "$wt" rev-parse --git-common-dir 2>/dev/null) || emit_infra "$wt is not a git worktree of $repo"
  case "$wt_common" in
    /*) ;;
    *) wt_common="$wt/$wt_common" ;;
  esac
  wt_common=$(cd -- "$wt_common" 2>/dev/null && pwd -P) || emit_infra "$wt has an invalid git directory"
  if [ "$wt_common" != "$common_dir" ]; then
    emit_infra "$wt belongs to a different git repository than $repo"
  fi
  wt_top=$(git -C "$wt" rev-parse --show-toplevel 2>/dev/null) || emit_infra "$wt is not a git worktree top-level"
  wt_top_real=$(cd -- "$wt_top" 2>/dev/null && pwd -P) || emit_infra "cannot resolve top-level of $wt"
  if [ "$wt_top_real" != "$wt_real" ]; then
    emit_infra "$wt is not a worktree root of $repo"
  fi
}

if [ "$mode" = "cleanup" ]; then
  if [ -n "$ref_name" ]; then
    git -C "$repo" update-ref -d "refs/heads/$ref_name" >/dev/null 2>&1 || true
  fi
  printf '\n%s\n' "$ok_mark"
  exit 0
fi

if [ "$mode" = "probe" ]; then
  if [ -e "$wt" ] || [ -L "$wt" ]; then
    verify_worktree
  else
    parent=$(dirname -- "$wt")
    [ -d "$parent" ] || emit_infra "parent directory does not exist for $wt"
    [ -w "$parent" ] || emit_infra "parent directory is not writable for $wt"
  fi
  [ -w "$common_dir" ] || emit_infra "git directory is not writable: $common_dir"
  printf '\n%s\n' "$ok_mark"
  exit 0
fi

[ "$mode" = "run" ] || emit_infra "unknown remote mode: $mode"
[ -w "$common_dir" ] || emit_infra "git directory is not writable: $common_dir"

donefile="$common_dir/relay-check-done.${nonce}"
catpidfile="$common_dir/relay-check-cat.${nonce}"
lock_file="$common_dir/relay-check.lock"
lock_dir="$common_dir/relay-check.lockdir"
use_lockdir=0

cleanup() {
  rm -f "$donefile" "$catpidfile"
  if [ "$use_lockdir" = 1 ]; then
    rm -rf "$lock_dir"
  fi
}

if command -v flock >/dev/null 2>&1; then
  exec 9>"$lock_file" || emit_infra "cannot open lock file $lock_file"
  if ! flock -w "$lock_wait" 9; then
    emit_infra "remote check lock is busy after ${lock_wait}s"
  fi
  trap cleanup EXIT INT TERM HUP
else
  waited=0
  while ! mkdir "$lock_dir" 2>/dev/null; do
    if [ -f "$lock_dir/pid" ]; then
      old_pid=$(cat "$lock_dir/pid" 2>/dev/null || true)
      case "$old_pid" in
        ''|*[!0-9]*) ;;
        *)
          if ! kill -0 "$old_pid" 2>/dev/null; then
            rm -rf "$lock_dir"
            continue
          fi
          ;;
      esac
    fi
    if [ "$waited" -ge "$lock_wait" ]; then
      emit_infra "remote check lock is busy after ${lock_wait}s"
    fi
    sleep 1
    waited=$((waited + 1))
  done
  use_lockdir=1
  trap cleanup EXIT INT TERM HUP
  printf '%s\n' "$$" > "$lock_dir/pid" 2>/dev/null || true
fi

target_sha=$(git -C "$repo" rev-parse --verify "refs/heads/$ref_name" 2>/dev/null) || emit_infra "ref refs/heads/$ref_name not found in $repo"

if [ -e "$wt" ] || [ -L "$wt" ]; then
  verify_worktree
  git -C "$wt" reset --hard HEAD >/dev/null 2>&1 || emit_infra "git reset --hard failed in $wt"
  git -C "$wt" clean -fd >/dev/null 2>&1 || emit_infra "git clean -fd failed in $wt"
  git -C "$wt" checkout --detach --force "$target_sha" >/dev/null 2>&1 || emit_infra "git checkout --detach failed in $wt"
  git -C "$wt" reset --hard "$target_sha" >/dev/null 2>&1 || emit_infra "git reset --hard failed in $wt"
  git -C "$wt" clean -fd >/dev/null 2>&1 || emit_infra "git clean -fd failed in $wt"
else
  add_err=$(git -C "$repo" worktree add --detach "$wt" "$target_sha" 2>&1) || emit_infra "git worktree add --detach failed for $wt: $(printf '%s' "$add_err" | tr '\n' ' ')"
fi

run_dir="$wt"
if [ -n "$subdir" ]; then
  if [ -d "$wt/$subdir" ]; then
    run_dir="$wt/$subdir"
  else
    printf 'note: %s does not exist in the remote worktree; running at the top of the worktree instead\n' "$subdir"
  fi
fi

cd -- "$run_dir" || emit_infra "cannot enter directory $run_dir"

child_script="exec 2>&1
$script"

# POSIX redirects backgrounded commands' stdin from /dev/null; save it on fd 3 for the watchdog.
exec 3<&0
rm -f "$donefile" "$catpidfile"

if command -v setsid >/dev/null 2>&1; then
  setsid sh -c "$child_script" </dev/null 3<&- 9>&- &
  cpid=$!
elif command -v python3 >/dev/null 2>&1; then
  python3 -c 'import os,sys
try: os.setsid()
except OSError: pass
os.execvp(sys.argv[1], sys.argv[1:])' sh -c "$child_script" </dev/null 3<&- 9>&- &
  cpid=$!
elif command -v perl >/dev/null 2>&1; then
  perl -MPOSIX -e 'eval { POSIX::setsid() }; exec @ARGV' sh -c "$child_script" </dev/null 3<&- 9>&- &
  cpid=$!
else
  set -m 2>/dev/null || true
  sh -c "$child_script" </dev/null 3<&- 9>&- &
  cpid=$!
fi

(
  cat <&3 >/dev/null 2>&1 &
  catpid=$!
  printf '%s\n' "$catpid" > "$catpidfile" 2>/dev/null || true
  wait "$catpid" 2>/dev/null || true
  if [ ! -e "$donefile" ] && kill -0 "$cpid" 2>/dev/null; then
    kill -TERM -- "-$cpid" 2>/dev/null || kill -TERM "$cpid" 2>/dev/null || true
    i=0
    while kill -0 "$cpid" 2>/dev/null && [ "$i" -lt 5 ]; do
      sleep 0.2 2>/dev/null || sleep 1
      i=$((i + 1))
    done
    kill -KILL -- "-$cpid" 2>/dev/null || kill -KILL "$cpid" 2>/dev/null || true
  fi
) &
wpid=$!
exec 3<&-

wait "$cpid"
rc=$?
: > "$donefile"
if [ -f "$catpidfile" ]; then
  catpid=$(cat "$catpidfile" 2>/dev/null || true)
  if [ -n "$catpid" ]; then
    kill "$catpid" 2>/dev/null || true
  fi
fi
kill "$wpid" 2>/dev/null || true
printf '\n%s:%d\n' "$rc_mark" "$rc"
exit 0
"#;

/// Check reachability, that `PATH` is a git repository, and that `<PATH>-relay-check` is usable.
pub fn probe_with_retry(
    host: &AcceptHost,
    path_var: &OsStr,
    limit: Duration,
    retry_pause: Duration,
    cancel: Option<&AtomicBool>,
) -> RemoteCheck {
    let probe_limit = limit.clamp(Duration::from_secs(1), PROBE_TIMEOUT);
    with_retry(retry_pause, cancel, || {
        run_remote_mode(host, path_var, "probe", "", "", "", probe_limit, cancel)
    })
}

/// Push `commit` to `refs/heads/<ref_name>` and run `script` in `subdir` on `host`.
#[allow(clippy::too_many_arguments)]
pub fn run_check_with_retry(
    host: &AcceptHost,
    path_var: &OsStr,
    local_repo: &Path,
    commit: &str,
    ref_name: &str,
    subdir: &str,
    script: &str,
    limit: Duration,
    retry_pause: Duration,
    cancel: Option<&AtomicBool>,
) -> RemoteCheck {
    with_retry(retry_pause, cancel, || {
        match push_commit(host, path_var, local_repo, commit, ref_name, cancel) {
            PushResult::Ok => {}
            PushResult::Cancelled => return RemoteCheck::Cancelled,
            PushResult::Failed(why) => return RemoteCheck::Unavailable(why),
        }
        run_remote_mode(
            host, path_var, "run", ref_name, subdir, script, limit, cancel,
        )
    })
}

/// Best-effort deletion of `refs/heads/<ref_name>` on the host after a run ends.
pub fn cleanup_ref(host: &AcceptHost, path_var: &OsStr, ref_name: &str) {
    let _ = run_remote_mode(
        host,
        path_var,
        "cleanup",
        ref_name,
        "",
        "",
        CLEANUP_TIMEOUT,
        None,
    );
}

fn with_retry(
    pause: Duration,
    cancel: Option<&AtomicBool>,
    mut f: impl FnMut() -> RemoteCheck,
) -> RemoteCheck {
    match f() {
        RemoteCheck::Unavailable(first_err) => {
            if !pause.is_zero() && sleep_cancelable(pause, cancel) {
                return RemoteCheck::Cancelled;
            }
            match f() {
                RemoteCheck::Unavailable(second_err) => {
                    if second_err == first_err {
                        RemoteCheck::Unavailable(second_err)
                    } else {
                        RemoteCheck::Unavailable(format!("{second_err} (first try: {first_err})"))
                    }
                }
                other => other,
            }
        }
        other => other,
    }
}

fn sleep_cancelable(dur: Duration, cancel: Option<&AtomicBool>) -> bool {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
    cancel.is_some_and(|c| c.load(Ordering::SeqCst))
}

enum PushResult {
    Ok,
    Cancelled,
    Failed(String),
}

fn push_commit(
    host: &AcceptHost,
    path_var: &OsStr,
    local_repo: &Path,
    commit: &str,
    ref_name: &str,
    cancel: Option<&AtomicBool>,
) -> PushResult {
    let ssh_bin = resolve_ssh(path_var);
    let mut cmd = Command::new("git");
    cmd.current_dir(local_repo)
        .stdin(Stdio::null())
        .env("GIT_SSH_COMMAND", git_ssh_command(&ssh_bin))
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "push",
            "--force",
            "--",
            &host.git_dest(),
            &format!("{commit}:refs/heads/{ref_name}"),
        ]);
    match pipishrimp_core::external::run_limited(cmd, PUSH_TIMEOUT, cancel) {
        Ok(o) if o.cancelled => PushResult::Cancelled,
        Ok(o) if o.timed_out => {
            PushResult::Failed(format!("git push to {} timed out", host.git_dest()))
        }
        Ok(o) if o.exit == Some(0) => PushResult::Ok,
        Ok(o) => {
            let detail = tail(o.output().trim(), 300).replace('\n', "; ");
            if detail.is_empty() {
                PushResult::Failed(format!(
                    "git push to {} failed (exit {})",
                    host.git_dest(),
                    o.exit
                        .map_or_else(|| "signal".to_string(), |c| c.to_string())
                ))
            } else {
                PushResult::Failed(format!("git push to {} failed: {detail}", host.git_dest()))
            }
        }
        Err(e) => PushResult::Failed(format!("could not run git push: {e}")),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_remote_mode(
    host: &AcceptHost,
    path_var: &OsStr,
    mode: &str,
    ref_name: &str,
    subdir: &str,
    script: &str,
    limit: Duration,
    cancel: Option<&AtomicBool>,
) -> RemoteCheck {
    let nonce = next_nonce();
    let lock_wait = limit.as_secs().clamp(1, 600);
    let remote_cmd = format!(
        "sh -c {} _ {} {} {}",
        sh_quote(REMOTE_BOOTSTRAP),
        mode,
        nonce,
        lock_wait
    );
    let ssh_bin = resolve_ssh(path_var);
    let mut cmd = Command::new(&ssh_bin);
    cmd.args(SSH_OPTIONS).arg(&host.host).arg(&remote_cmd);

    let mut payload = String::new();
    payload.push_str(&host.path);
    payload.push('\n');
    payload.push_str(ref_name);
    payload.push('\n');
    payload.push_str(subdir);
    payload.push('\n');
    if !script.is_empty() {
        payload.push_str(script);
        if !script.ends_with('\n') {
            payload.push('\n');
        }
    }
    payload.push_str(&format!("__PIPISHRIMP_END_{nonce}__\n"));

    let outcome = match run_ssh_with_stdin(cmd, payload.as_bytes(), limit, cancel) {
        Ok(o) => o,
        Err(e) => return RemoteCheck::Unavailable(format!("could not start ssh: {e}")),
    };
    parse_remote_output(mode, &nonce, outcome)
}

#[derive(Debug)]
struct SshOutcome {
    exit: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
    cancelled: bool,
}

fn parse_remote_output(mode: &str, nonce: &str, o: SshOutcome) -> RemoteCheck {
    if o.cancelled {
        return RemoteCheck::Cancelled;
    }
    let infra_prefix = format!("\n__PIPISHRIMP_INFRA_{nonce}__:");
    let infra_start = format!("__PIPISHRIMP_INFRA_{nonce}__:");
    if let Some(msg) = find_marker_value(&o.stdout, &infra_prefix, &infra_start) {
        let clean = msg.trim().to_string();
        return RemoteCheck::Unavailable(if clean.is_empty() {
            "remote check could not run".to_string()
        } else {
            clean
        });
    }
    if mode == "run" {
        let rc_prefix = format!("\n__PIPISHRIMP_RC_{nonce}__:");
        let rc_start = format!("__PIPISHRIMP_RC_{nonce}__:");
        if let Some((at, val)) = find_marker_pos_and_value(&o.stdout, &rc_prefix, &rc_start) {
            let code_str = val.lines().next().unwrap_or("").trim();
            if let Ok(code) = code_str.parse::<i32>() {
                let stdout = o.stdout[..at].to_string();
                if o.timed_out {
                    return RemoteCheck::Ran(Outcome {
                        exit: None,
                        stdout,
                        stderr: o.stderr,
                        timed_out: true,
                        cancelled: false,
                        stalled: false,
                    });
                }
                return RemoteCheck::Ran(Outcome {
                    exit: Some(code),
                    stdout,
                    stderr: o.stderr,
                    timed_out: false,
                    cancelled: false,
                    stalled: false,
                });
            }
        }
        if o.timed_out {
            return RemoteCheck::Ran(Outcome {
                exit: None,
                stdout: o.stdout,
                stderr: o.stderr,
                timed_out: true,
                cancelled: false,
                stalled: false,
            });
        }
    } else {
        let ok_prefix = format!("\n__PIPISHRIMP_OK_{nonce}__");
        let ok_start = format!("__PIPISHRIMP_OK_{nonce}__");
        if o.stdout.contains(&ok_prefix) || o.stdout.starts_with(&ok_start) {
            return RemoteCheck::Ran(Outcome {
                exit: Some(0),
                stdout: String::new(),
                stderr: o.stderr,
                timed_out: false,
                cancelled: false,
                stalled: false,
            });
        }
        if o.timed_out {
            return RemoteCheck::Unavailable(format!("ssh {mode} timed out"));
        }
    }
    let detail = tail(&format!("{}{}", o.stderr, o.stdout), 300)
        .trim()
        .replace('\n', "; ");
    let exit_desc = match o.exit {
        Some(c) => format!("ssh exited {c}"),
        None => "ssh stopped by a signal".to_string(),
    };
    if detail.is_empty() {
        RemoteCheck::Unavailable(exit_desc)
    } else {
        RemoteCheck::Unavailable(format!("{exit_desc}: {detail}"))
    }
}

fn find_marker_value<'a>(text: &'a str, prefixed: &str, at_start: &str) -> Option<&'a str> {
    find_marker_pos_and_value(text, prefixed, at_start).map(|(_, v)| v.lines().next().unwrap_or(""))
}

fn find_marker_pos_and_value<'a>(
    text: &'a str,
    prefixed: &str,
    at_start: &str,
) -> Option<(usize, &'a str)> {
    if let Some(pos) = text.rfind(prefixed) {
        return Some((pos, &text[pos + prefixed.len()..]));
    }
    if let Some(rest) = text.strip_prefix(at_start) {
        return Some((0, rest));
    }
    None
}

fn run_ssh_with_stdin(
    mut command: Command,
    payload: &[u8],
    limit: Duration,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<SshOutcome> {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group so a fallback kill reaches ssh and any helpers it spawned.
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = command.spawn()?;
    #[cfg(unix)]
    let mut group = GroupGuard::new(child.id());

    let out = spawn_collect(child.stdout.take());
    let err = spawn_collect(child.stderr.take());
    let mut stdin = child.stdin.take();
    if let Some(pipe) = stdin.as_mut() {
        let _ = pipe.write_all(payload);
        let _ = pipe.flush();
    }

    let start = Instant::now();
    let mut timed_out = false;
    let mut cancelled = false;
    let exit;
    loop {
        if let Some(status) = child.try_wait()? {
            exit = status.code();
            drop(stdin.take());
            break;
        }
        let cancel_now = cancel.is_some_and(|c| c.load(Ordering::SeqCst));
        let timeout_now = start.elapsed() >= limit;
        if cancel_now || timeout_now {
            cancelled = cancel_now;
            timed_out = !cancel_now;
            // Closing stdin notifies the remote watchdog to kill its process group before we kill
            // local ssh if it still lingers.
            drop(stdin.take());
            exit = wait_for_grace(&mut child, REMOTE_STOP_GRACE).or_else(|| {
                kill_child_group(&mut child);
                child.wait().ok().and_then(|s| s.code())
            });
            break;
        }
        std::thread::sleep(POLL);
    }

    #[cfg(unix)]
    {
        group.disarm();
        drop(group);
    }
    let deadline = Instant::now() + PIPE_WAIT;
    Ok(SshOutcome {
        exit,
        stdout: out.take_until(deadline),
        stderr: err.take_until(deadline),
        timed_out,
        cancelled,
    })
}

fn wait_for_grace(child: &mut Child, grace: Duration) -> Option<i32> {
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) => std::thread::sleep(POLL),
            Err(_) => return None,
        }
    }
    None
}

#[cfg(unix)]
fn kill_child_group(child: &mut Child) {
    let pid = child.id();
    // SAFETY: negative pid targets the session/group created with setsid() for this ssh child.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_child_group(child: &mut Child) {
    let _ = child.kill();
}

#[cfg(unix)]
struct GroupGuard {
    pid: u32,
    armed: bool,
}

#[cfg(unix)]
impl GroupGuard {
    fn new(pid: u32) -> Self {
        Self { pid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for GroupGuard {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: negative pid targets the session/group created with setsid() for this ssh child.
            unsafe {
                libc::kill(-(self.pid as i32), libc::SIGKILL);
            }
        }
    }
}

struct CollectState {
    raw: Vec<u8>,
    done: bool,
}

struct Collected {
    lock: Mutex<CollectState>,
    cv: Condvar,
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

    fn append(&self, bytes: &[u8]) -> bool {
        let mut guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        if guard.done {
            return false;
        }
        guard.raw.extend_from_slice(bytes);
        if guard.raw.len() > STDOUT_CAP.saturating_add(STDOUT_SLACK) {
            let cut = guard.raw.len() - STDOUT_CAP;
            guard.raw.drain(..cut);
        }
        true
    }

    fn finish(&self) {
        let mut guard = self.lock.lock().unwrap_or_else(|p| p.into_inner());
        guard.done = true;
        self.cv.notify_all();
    }
}

struct Finish(Arc<Collected>);
impl Drop for Finish {
    fn drop(&mut self) {
        self.0.finish();
    }
}

struct Collecting {
    shared: Arc<Collected>,
    thread: std::thread::JoinHandle<()>,
}

impl Collecting {
    fn take_until(self, deadline: Instant) -> String {
        let Collecting { shared, thread } = self;
        let mut guard = shared.lock.lock().unwrap_or_else(|p| p.into_inner());
        let mut finished = guard.done;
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
            finished = guard.done;
        }
        guard.done = true;
        let mut raw = std::mem::take(&mut guard.raw);
        drop(guard);
        if finished || thread.is_finished() {
            let _ = thread.join();
        }
        if raw.len() > STDOUT_CAP {
            let cut = raw.len() - STDOUT_CAP;
            raw.drain(..cut);
        }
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
                        if !writing.append(&tmp[..n]) {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
    });
    Collecting { shared, thread }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_host_parsing_and_validation() {
        let ok = AcceptHost::parse("build@host:/srv/repo").unwrap();
        assert_eq!(ok.host, "build@host");
        assert_eq!(ok.path, "/srv/repo");
        assert_eq!(ok.git_dest(), "build@host:/srv/repo");

        let rel = AcceptHost::parse("box:code/my repo").unwrap();
        assert_eq!(rel.host, "box");
        assert_eq!(rel.path, "code/my repo");

        let quoted = AcceptHost::parse("box:/tmp/a'b \"c\" $d").unwrap();
        assert_eq!(quoted.path, "/tmp/a'b \"c\" $d");

        let v6 = AcceptHost::parse("[::1]:/srv/repo").unwrap();
        assert_eq!(v6.host, "[::1]");
        assert_eq!(v6.path, "/srv/repo");

        for bad in [
            "",
            "no-colon",
            ":/path",
            "host:",
            "host:/",
            "-host:/path",
            "-oProxyCommand=x:/path",
            "bad host:/path",
            "bad\thost:/path",
            "host:/bad\npath",
        ] {
            assert!(AcceptHost::parse(bad).is_err(), "should reject `{bad}`");
        }
    }

    #[test]
    fn sh_quote_escapes_single_quotes() {
        assert_eq!(sh_quote("plain"), "'plain'");
        assert_eq!(sh_quote("a b'c$d"), r"'a b'\''c$d'");
    }

    #[test]
    fn parse_remote_output_distinguishes_command_255_from_ssh_255() {
        let cmd_255 = SshOutcome {
            exit: Some(255),
            stdout: "boom\n__PIPISHRIMP_RC_abc__:255\n".into(),
            stderr: String::new(),
            timed_out: false,
            cancelled: false,
        };
        match parse_remote_output("run", "abc", cmd_255) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(255));
                assert_eq!(o.stdout, "boom");
            }
            other => panic!("expected Ran(255), got {other:?}"),
        }

        let ssh_255 = SshOutcome {
            exit: Some(255),
            stdout: String::new(),
            stderr: "Permission denied (publickey).\n".into(),
            timed_out: false,
            cancelled: false,
        };
        match parse_remote_output("run", "abc", ssh_255) {
            RemoteCheck::Unavailable(msg) => {
                assert!(msg.contains("ssh exited 255"), "{msg}");
                assert!(msg.contains("Permission denied"), "{msg}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        let infra = SshOutcome {
            exit: Some(0),
            stdout: "\n__PIPISHRIMP_INFRA_abc__:remote path does not exist: /nope\n".into(),
            stderr: String::new(),
            timed_out: false,
            cancelled: false,
        };
        match parse_remote_output("run", "abc", infra) {
            RemoteCheck::Unavailable(msg) => {
                assert_eq!(msg, "remote path does not exist: /nope");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        let ok_trailing = SshOutcome {
            exit: Some(0),
            stdout: "line1\n\n__PIPISHRIMP_RC_abc__:0\n".into(),
            stderr: String::new(),
            timed_out: false,
            cancelled: false,
        };
        match parse_remote_output("run", "abc", ok_trailing) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(0));
                assert_eq!(o.stdout, "line1\n");
            }
            other => panic!("expected Ran(0), got {other:?}"),
        }
    }

    #[test]
    fn parse_remote_output_timeout_and_cancel() {
        let timed_out = SshOutcome {
            exit: None,
            stdout: "partial".into(),
            stderr: String::new(),
            timed_out: true,
            cancelled: false,
        };
        match parse_remote_output("run", "abc", timed_out) {
            RemoteCheck::Ran(o) => {
                assert!(o.timed_out);
                assert_eq!(o.stdout, "partial");
            }
            other => panic!("expected Ran(timed_out), got {other:?}"),
        }

        let cancelled = SshOutcome {
            exit: None,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
            cancelled: true,
        };
        assert!(matches!(
            parse_remote_output("run", "abc", cancelled),
            RemoteCheck::Cancelled
        ));
    }

    #[cfg(unix)]
    #[test]
    fn remote_bootstrap_syntax_and_stale_mkdir_lock_recovery() {
        let out = Command::new("sh")
            .args(["-n", "-c", REMOTE_BOOTSTRAP])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "bootstrap syntax error: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Stale mkdir lock directory (dead pid) should be reclaimed cleanly.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("f.txt"), "ok\n").unwrap();
        pipishrimp_core::external::git(&repo, &["init", "-q"]);
        pipishrimp_core::external::git(&repo, &["add", "-A"]);
        pipishrimp_core::external::git(&repo, &["commit", "-q", "-m", "init"]);
        let sha = pipishrimp_core::external::git(&repo, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        pipishrimp_core::external::git(&repo, &["update-ref", "refs/heads/relay-check/t1", &sha]);

        let lock_dir = repo.join(".git/relay-check.lockdir");
        std::fs::create_dir_all(&lock_dir).unwrap();
        let mut dead = Command::new("true").spawn().unwrap();
        let dead_pid = dead.id();
        let _ = dead.wait();
        std::fs::write(lock_dir.join("pid"), format!("{dead_pid}\n")).unwrap();

        let nonce = "deadbeef";
        let payload = format!(
            "{}\nrelay-check/t1\n\ncat f.txt\n__PIPISHRIMP_END_{nonce}__\n",
            repo.display()
        );
        // Exercise the bootstrap end-to-end; when `flock` is absent this also verifies stale
        // `mkdir` lock directory reclamation.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", REMOTE_BOOTSTRAP, "_", "run", nonce, "2"]);
        let outcome =
            run_ssh_with_stdin(cmd, payload.as_bytes(), Duration::from_secs(5), None).unwrap();
        match parse_remote_output("run", nonce, outcome) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(0), "{}", o.output());
                assert_eq!(o.stdout, "ok\n");
            }
            other => panic!("expected Ran(0), got {other:?}"),
        }
        let has_flock = Command::new("sh")
            .args(["-c", "command -v flock >/dev/null 2>&1"])
            .status()
            .is_ok_and(|s| s.success());
        if !has_flock {
            assert!(!lock_dir.exists());
        }
    }
}
