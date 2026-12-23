//! Remote `--accept-host <HOST:PATH>` execution over system `ssh` and `git`.
//!
//! Each check pushes the commit to `refs/heads/relay-check/<run id>` on the host and checks it out
//! detached in one reusable worktree `<PATH>-relay-check`, keeping ignored build caches across
//! checks while cleaning tracked/untracked leftovers (`git reset --hard`, `git clean -ffd`, never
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
/// Short grace once the remote RC marker has already been read (a background child may keep ssh open).
const RC_EXIT_GRACE: Duration = Duration::from_millis(150);
/// Time allowed to wait for the remote lock before reporting unavailable: the host may only be
/// busy with other relays' checks.
const LOCK_WAIT_SECS: u64 = 6 * 60 * 60;
/// Time for the ssh connection, and again for checkout and clean once the lock is taken.
const SETUP_EXTRA_SECS: u64 = 180;
const DEFAULT_SETUP_LIMIT: Duration = Duration::from_secs(SETUP_EXTRA_SECS);
/// Bound waiting for stdout/stderr readers once the local ssh child is gone.
const PIPE_WAIT: Duration = Duration::from_secs(2);
/// Shorter pipe drain when we already read the RC marker line.
const RC_PIPE_WAIT: Duration = Duration::from_millis(150);
const POLL: Duration = Duration::from_millis(25);
const STDOUT_CAP: usize = 16 * 1024 * 1024;
const STDOUT_SLACK: usize = STDOUT_CAP;

static NONCE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Parsed `--accept-host <HOST:PATH>` specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptHost {
    pub raw: String,
    /// Host passed to `ssh` (IPv6 addresses have brackets stripped).
    pub host: String,
    /// Host passed to `git push` (IPv6 addresses keep brackets).
    git_host: String,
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
        let (host, git_host, path) = if let Some(rest) = spec.strip_prefix('[') {
            let Some((addr, p)) = rest.split_once("]:") else {
                return Err("expected <HOST:PATH> (missing `]:` after bracketed host)".to_string());
            };
            if addr.is_empty() {
                return Err("host is empty (expected <HOST:PATH>)".to_string());
            }
            if addr.contains(['[', ']']) {
                return Err(format!("refusing host `[{addr}]`: invalid brackets"));
            }
            (addr.to_string(), format!("[{addr}]"), p)
        } else if let Some((user, rest)) = spec.split_once("@[") {
            if user.is_empty() {
                return Err("user before `@` is empty (expected <USER@[HOST]:PATH>)".to_string());
            }
            if user.contains('@') {
                return Err(format!("refusing host `{user}@[{rest}`: invalid `@`"));
            }
            let Some((addr, p)) = rest.split_once("]:") else {
                return Err("expected <HOST:PATH> (missing `]:` after bracketed host)".to_string());
            };
            if addr.is_empty() {
                return Err("host is empty (expected <HOST:PATH>)".to_string());
            }
            if addr.contains(['[', ']']) {
                return Err(format!("refusing host `{user}@[{addr}]`: invalid brackets"));
            }
            (format!("{user}@{addr}"), format!("{user}@[{addr}]"), p)
        } else {
            let Some((h, p)) = spec.split_once(':') else {
                return Err("expected <HOST:PATH> (missing `:` separating host and path)".into());
            };
            (h.to_string(), h.to_string(), p)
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
            host,
            git_host,
            path: path.to_string(),
        })
    }

    /// `HOST:PATH` destination passed to `git push`.
    pub fn git_dest(&self) -> String {
        format!("{}:{}", self.git_host, self.path)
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
waitlock_mark="__PIPISHRIMP_WAITLOCK_${nonce}__"
locked_mark="__PIPISHRIMP_LOCKED_${nonce}__"
start_mark="__PIPISHRIMP_START_${nonce}__"
rc_mark="__PIPISHRIMP_RC_${nonce}__"

use_lockdir=0
lock_dir=""
catpidfile=""
gatefile=""
cpid=""
wpid=""
has_pgrp=0

emit_infra() {
  printf '\n%s:%s\n' "$infra_mark" "$1"
  exit 0
}

kill_group() {
  sig="$1"
  # dash's kill builtin rejects `--` before `-PGID`; `kill -SIG -PGID` works in dash, bash, and macOS sh.
  if [ "$has_pgrp" = 1 ]; then
    kill "-$sig" "-$cpid" 2>/dev/null || kill "-$sig" "$cpid" 2>/dev/null || true
  else
    kill "-$sig" "$cpid" 2>/dev/null || true
  fi
}

group_alive() {
  if [ "$has_pgrp" = 1 ]; then
    kill -0 "-$cpid" 2>/dev/null || kill -0 "$cpid" 2>/dev/null
  else
    kill -0 "$cpid" 2>/dev/null
  fi
}

stop_child_group() {
  [ -n "$cpid" ] || return 0
  kill_group TERM
  i=0
  while group_alive && [ "$i" -lt 5 ]; do
    sleep 0.2 2>/dev/null || sleep 1
    i=$((i + 1))
  done
  kill_group KILL
}

kill_watchdog_cat() {
  if [ -n "$catpidfile" ] && [ -f "$catpidfile" ]; then
    catpid=$(cat "$catpidfile" 2>/dev/null || true)
    if [ -n "$catpid" ]; then
      kill "$catpid" 2>/dev/null || true
    fi
  fi
}

cleanup() {
  kill_watchdog_cat
  if [ -n "$wpid" ]; then
    kill "$wpid" 2>/dev/null || true
  fi
  [ -n "$gatefile" ] && rm -f "$gatefile"
  [ -n "$catpidfile" ] && rm -f "$catpidfile"
  if [ "$use_lockdir" = 1 ] && [ -n "$lock_dir" ]; then
    if [ -f "$lock_dir/pid" ] && [ "$(cat "$lock_dir/pid" 2>/dev/null || true)" = "$$" ]; then
      rm -rf "$lock_dir"
    fi
  fi
}

on_interrupt() {
  trap '' INT TERM HUP
  kill_watchdog_cat
  if [ -n "$wpid" ]; then
    kill "$wpid" 2>/dev/null || true
    wait "$wpid" 2>/dev/null || true
    wpid=""
  fi
  stop_child_group
  emit_infra "remote check was interrupted"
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

is_bare=$(git -C "$repo" rev-parse --is-bare-repository 2>/dev/null || true)
if [ "$is_bare" = "true" ]; then
  if [ "$repo_real" != "$common_dir" ]; then
    emit_infra "remote path must be the root of a git checkout or bare repository: $repo"
  fi
else
  repo_top=$(git -C "$repo" rev-parse --show-toplevel 2>/dev/null) || emit_infra "remote path is not a git repository root: $repo"
  repo_top_real=$(cd -- "$repo_top" 2>/dev/null && pwd -P) || emit_infra "cannot resolve repository root for $repo"
  if [ "$repo_top_real" != "$repo_real" ]; then
    emit_infra "remote path must be the root of a git checkout or bare repository (repository root is $repo_top): $repo"
  fi
fi

wt="${repo}-relay-check"

# A repository closed to others: its check worktree is too, whatever the umask.
closed=0
case "$(ls -ld "$repo_real" 2>/dev/null)" in
  ????--[-S]--[-T]*) closed=1 ;;
esac

# Git's first fatal or error line (it names the file) and the end of its text, on one line.
last_lines() {
  first=$(printf '%s\n' "$1" | grep -E '^(fatal|error):' | head -n 1)
  end=$(printf '%s\n' "$1" | tail -n 3)
  case "$end" in *"$first"*) first= ;; esac
  printf '%s\n' "$first" "$end" | tr '\n' ' '
}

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

make_untracked_dirs_writable() {
  (
    cd -- "$wt" || exit 0
    git -c core.quotepath=false ls-files --others --exclude-standard --directory -z 2>/dev/null \
      | xargs -0 sh -c '
          for p in "$@"; do
            [ -n "$p" ] || continue
            p="${p%/}"
            case "$p" in
              /*|.|..|*/../*|../*|*/..) continue ;;
            esac
            [ ! -L "./$p" ] && [ -d "./$p" ] || continue
            find -P "./$p" -type d -exec chmod u+w {} + 2>/dev/null || true
          done
        ' _ 2>/dev/null || true
  )
}

clean_worktree() {
  if clean_err=$(git -C "$wt" clean -ffd 2>&1); then
    return 0
  fi
  # A prior check may have left read-only untracked directories; make only those writable
  # without following symlinks, then retry once.
  make_untracked_dirs_writable
  if clean_err=$(git -C "$wt" clean -ffd 2>&1); then
    return 0
  fi
  emit_infra "git clean -ffd failed in $wt: $(printf '%s' "$clean_err" | tr '\n' ' ')"
}

if [ "$mode" = "cleanup" ]; then
  if [ -n "$ref_name" ]; then
    git -C "$repo" update-ref -d "refs/heads/$ref_name" >/dev/null 2>&1 ||
      emit_infra "could not delete $ref_name"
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

gatefile="$common_dir/relay-check-gate.${nonce}"
catpidfile="$common_dir/relay-check-cat.${nonce}"
lock_file="$common_dir/relay-check.lock"
lock_dir="$common_dir/relay-check.lockdir"

trap cleanup EXIT
trap on_interrupt INT TERM HUP

if command -v flock >/dev/null 2>&1; then
  exec 9>"$lock_file" || emit_infra "cannot open lock file $lock_file"
  if ! flock -n 9; then
    first_wait=3
    [ "$lock_wait" -lt "$first_wait" ] && first_wait="$lock_wait"
    if [ "$first_wait" -le 0 ] || ! flock -w "$first_wait" 9; then
      if [ "$lock_wait" -le "$first_wait" ]; then
        emit_infra "remote check lock is busy after ${lock_wait}s: other relay checks held it"
      fi
      printf '\n%s\n' "$waitlock_mark"
      rest=$((lock_wait - first_wait))
      if ! flock -w "$rest" 9; then
        emit_infra "remote check lock is busy after ${lock_wait}s: other relay checks held it"
      fi
    fi
  fi
else
  waited=0
  tries=0
  started=$(date +%s)
  nopid_secs=0
  waitlock_sent=0
  while ! mkdir "$lock_dir" 2>/dev/null; do
    tries=$((tries + 1))
    waited=$(($(date +%s) - started))
    if [ -f "$lock_dir/pid" ]; then
      old_pid=$(cat "$lock_dir/pid" 2>/dev/null || true)
      case "$old_pid" in
        ''|*[!0-9]*)
          nopid_secs=$((nopid_secs + 1))
          ;;
        *)
          nopid_secs=0
          if ! kill -0 "$old_pid" 2>/dev/null; then
            # Move aside first so taking over a dead lock is atomic; verify before deleting.
            stale_dir="${lock_dir}.stale.${nonce}.${tries}"
            if mv "$lock_dir" "$stale_dir" 2>/dev/null; then
              stale_pid=$(cat "$stale_dir/pid" 2>/dev/null || true)
              if [ "$stale_pid" = "$old_pid" ]; then
                rm -rf "$stale_dir"
                continue
              fi
              if [ ! -e "$lock_dir" ]; then
                mv "$stale_dir" "$lock_dir" 2>/dev/null || true
              fi
            fi
            continue
          fi
          ;;
      esac
    else
      nopid_secs=$((nopid_secs + 1))
    fi
    if [ "$nopid_secs" -ge 5 ]; then
      stale_dir="${lock_dir}.stale.${nonce}.${tries}"
      if mv "$lock_dir" "$stale_dir" 2>/dev/null; then
        stale_pid=$(cat "$stale_dir/pid" 2>/dev/null || true)
        case "$stale_pid" in
          ''|*[!0-9]*)
            rm -rf "$stale_dir"
            nopid_secs=0
            continue
            ;;
          *)
            if ! kill -0 "$stale_pid" 2>/dev/null; then
              rm -rf "$stale_dir"
              nopid_secs=0
              continue
            fi
            if [ ! -e "$lock_dir" ]; then
              mv "$stale_dir" "$lock_dir" 2>/dev/null || true
            fi
            ;;
        esac
      fi
      nopid_secs=0
    fi
    if [ "$waited" -ge "$lock_wait" ]; then
      emit_infra "remote check lock is busy after ${lock_wait}s: other relay checks held it"
    fi
    if [ "$waited" -ge 3 ] && [ "$waitlock_sent" = 0 ]; then
      printf '\n%s\n' "$waitlock_mark"
      waitlock_sent=1
    fi
    sleep 1
  done
  if printf '%s\n' "$$" > "$lock_dir/pid.tmp.$$" 2>/dev/null && mv "$lock_dir/pid.tmp.$$" "$lock_dir/pid" 2>/dev/null; then
    use_lockdir=1
  else
    rm -rf "$lock_dir"
    emit_infra "cannot write lock pid in $lock_dir"
  fi
fi

# The setup from here on has a limit of its own.
printf '\n%s\n' "$locked_mark"

target_sha=$(git -C "$repo" rev-parse --verify "refs/heads/$ref_name" 2>/dev/null) || emit_infra "ref refs/heads/$ref_name not found in $repo"

if [ -e "$wt" ] || [ -L "$wt" ]; then
  verify_worktree
  if [ "$closed" = 1 ]; then
    chmod 700 "$wt" || emit_infra "cannot close $wt to others"
  fi
  git_err=$(git -C "$wt" reset --hard HEAD 2>&1) || emit_infra "git reset --hard failed in $wt: $(last_lines "$git_err")"
  clean_worktree
  git_err=$(git -C "$wt" checkout --detach --force "$target_sha" 2>&1) || emit_infra "git checkout --detach failed in $wt: $(last_lines "$git_err")"
  git_err=$(git -C "$wt" reset --hard "$target_sha" 2>&1) || emit_infra "git reset --hard failed in $wt: $(last_lines "$git_err")"
  clean_worktree
else
  made_dir=0
  if [ "$closed" = 1 ] && [ ! -e "$wt" ]; then
    mkdir -m 700 "$wt" || emit_infra "cannot create $wt"
    made_dir=1
  fi
  # --force re-registers cleanly if the directory was removed with rm -rf (without global prune).
  if ! add_err=$(git -C "$repo" worktree add --force --detach "$wt" "$target_sha" 2>&1); then
    [ "$made_dir" = 1 ] && rmdir "$wt" 2>/dev/null
    emit_infra "git worktree add --force --detach failed for $wt: $(printf '%s' "$add_err" | tr '\n' ' ')"
  fi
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
rm -f "$gatefile" "$catpidfile"

# Probe launchers from the run directory before START so a shadowed module (e.g. signal.py) or
# broken interpreter falls through without eating acceptance time.
launcher=sh
if command -v python3 >/dev/null 2>&1 && python3 -I -c 'import os,signal,sys' </dev/null >/dev/null 2>&1 3<&- 9>&-; then
  launcher=python3
elif command -v perl >/dev/null 2>&1 && perl -MPOSIX -e '1' </dev/null >/dev/null 2>&1 3<&- 9>&-; then
  launcher=perl
elif command -v setsid >/dev/null 2>&1 && setsid sh -c ':' </dev/null >/dev/null 2>&1 3<&- 9>&-; then
  launcher=setsid
fi

# Tell the client the acceptance command is about to start so its timeout begins here.
printf '\n%s\n' "$start_mark"

# Prefer python3/perl because backgrounded POSIX commands ignore SIGINT/SIGQUIT (and python3 ignores SIGPIPE).
has_pgrp=1
case "$launcher" in
  python3)
    python3 -I -c 'import os,signal,sys
for s in (signal.SIGINT, signal.SIGQUIT, signal.SIGPIPE):
    signal.signal(s, signal.SIG_DFL)
try: os.setsid()
except OSError: pass
os.execvp(sys.argv[1], sys.argv[1:])' sh -c "$child_script" </dev/null 3<&- 9>&- &
    cpid=$!
    ;;
  perl)
    perl -MPOSIX -e 'for (qw(INT QUIT PIPE)) { $SIG{$_} = "DEFAULT"; } eval { POSIX::setsid() }; exec @ARGV or die $!' sh -c "$child_script" </dev/null 3<&- 9>&- &
    cpid=$!
    ;;
  setsid)
    setsid sh -c "$child_script" </dev/null 3<&- 9>&- &
    cpid=$!
    ;;
  *)
    set -m 2>/dev/null || true
    case "$-" in
      *m*) has_pgrp=1 ;;
      *) has_pgrp=0 ;;
    esac
    sh -c "$child_script" </dev/null 3<&- 9>&- &
    cpid=$!
    ;;
esac

(
  cat <&3 >/dev/null 2>&1 &
  catpid=$!
  printf '%s\n' "$catpid" > "$catpidfile" 2>/dev/null || true
  wait "$catpid" 2>/dev/null || true
  # Atomically claim stopping via symlink creation before TERM so main waits for KILL on the group.
  if ln -s stop "$gatefile" 2>/dev/null; then
    stop_child_group
  fi
) &
wpid=$!
exec 3<&-
# With the client gone the last printf would kill this shell before its EXIT trap cleans up. Set
# only now, so the command does not inherit it.
trap '' PIPE

wait "$cpid"
rc=$?
if ln -s done "$gatefile" 2>/dev/null; then
  kill_watchdog_cat
  kill "$wpid" 2>/dev/null || true
  wait "$wpid" 2>/dev/null || true
elif [ -L "$gatefile" ]; then
  # EOF claimed stopping; wait for the watchdog to finish TERM -> poll -> KILL before releasing the lock.
  wait "$wpid" 2>/dev/null || true
else
  kill_watchdog_cat
  kill "$wpid" 2>/dev/null || true
  wait "$wpid" 2>/dev/null || true
fi
wpid=""
# What the command left in the background could answer the next check. Its group only: the pid
# itself is reaped and may be someone else's by now.
if [ "$has_pgrp" = 1 ] && kill -TERM "-$cpid" 2>/dev/null; then
  i=0
  while kill -0 "-$cpid" 2>/dev/null && [ "$i" -lt 5 ]; do
    sleep 0.2 2>/dev/null || sleep 1
    i=$((i + 1))
  done
  kill -KILL "-$cpid" 2>/dev/null || true
fi
printf '\n%s:%d\n' "$rc_mark" "$rc"
exit 0
"#;

/// Check reachability, that `PATH` is the root of a git checkout or bare repository, and that
/// `<PATH>-relay-check` is usable.
pub fn probe_with_retry(
    host: &AcceptHost,
    path_var: &OsStr,
    retry_pause: Duration,
    cancel: Option<&AtomicBool>,
) -> RemoteCheck {
    with_retry(retry_pause, cancel, || {
        run_remote_mode_with_limits(
            host,
            path_var,
            "probe",
            "",
            "",
            "",
            PROBE_TIMEOUT,
            PROBE_TIMEOUT,
            PROBE_TIMEOUT.as_secs().max(1),
            cancel,
            &mut |_| {},
        )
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
    run_check_with_retry_notify(
        host,
        path_var,
        local_repo,
        commit,
        commit,
        ref_name,
        subdir,
        script,
        limit,
        retry_pause,
        cancel,
        &mut |_| {},
    )
}

/// Like [`run_check_with_retry`], calling `on_wait_lock(true)` if the check waits for the remote
/// lock longer than a few seconds, and then `on_wait_lock(false)` if it goes on to start.
/// `script` sees `base` as `RELAY_BASE`, and the host has that commit.
#[allow(clippy::too_many_arguments)]
pub fn run_check_with_retry_notify(
    host: &AcceptHost,
    path_var: &OsStr,
    local_repo: &Path,
    commit: &str,
    base: &str,
    ref_name: &str,
    subdir: &str,
    script: &str,
    limit: Duration,
    retry_pause: Duration,
    cancel: Option<&AtomicBool>,
    on_wait_lock: &mut dyn FnMut(bool),
) -> RemoteCheck {
    let script = format!("RELAY_BASE={}\nexport RELAY_BASE\n{script}", sh_quote(base));
    // Pushing `commit` brings `base` along, unless the branch was rewritten below it.
    let mut pushes = vec![commit];
    let mut ancestor = Command::new("git");
    ancestor.current_dir(local_repo).stdin(Stdio::null()).args([
        "merge-base",
        "--is-ancestor",
        base,
        commit,
    ]);
    let limit_git = Duration::from_secs(30);
    if !pipishrimp_core::external::run_limited(ancestor, limit_git, cancel)
        .is_ok_and(|o| o.exit == Some(0))
    {
        pushes.insert(0, base);
    }
    with_retry(retry_pause, cancel, || {
        for sha in &pushes {
            match push_commit(host, path_var, local_repo, sha, ref_name, cancel) {
                PushResult::Ok => {}
                PushResult::Cancelled => return (RemoteCheck::Cancelled, false),
                PushResult::Failed(why) => return (RemoteCheck::Unavailable(why), true),
            }
        }
        run_remote_mode_with_limits(
            host,
            path_var,
            "run",
            ref_name,
            subdir,
            &script,
            DEFAULT_SETUP_LIMIT,
            limit,
            LOCK_WAIT_SECS,
            cancel,
            on_wait_lock,
        )
    })
}

/// Best-effort deletion of `refs/heads/<ref_name>` on the host after a run ends.
pub fn cleanup_ref(host: &AcceptHost, path_var: &OsStr, ref_name: &str) {
    let (check, _) = run_remote_mode_with_limits(
        host,
        path_var,
        "cleanup",
        ref_name,
        "",
        "",
        CLEANUP_TIMEOUT,
        CLEANUP_TIMEOUT,
        CLEANUP_TIMEOUT.as_secs().max(1),
        None,
        &mut |_| {},
    );
    if let Some(note) = cleanup_note(host, ref_name, &check) {
        // Not `eprintln!`: this runs from a drop, and a closed stderr must not panic there.
        let _ = writeln!(std::io::stderr(), "{note}");
    }
}

/// What to say when the check branch may still be on the host.
fn cleanup_note(host: &AcceptHost, ref_name: &str, check: &RemoteCheck) -> Option<String> {
    if matches!(check, RemoteCheck::Ran(o) if o.exit == Some(0)) {
        return None;
    }
    // Relay's own branch names read best bare; a git branch may also hold `$`, `;` or `'`.
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./".contains(c);
    let name = if ref_name.chars().all(plain) {
        ref_name.to_string()
    } else {
        sh_quote(ref_name)
    };
    // The shell there expands `~` only outside quotes.
    let path = match host.path.strip_prefix("~/") {
        Some(rest) => format!("~/{}", sh_quote(rest)),
        None if host.path == "~" => "~".to_string(),
        None => sh_quote(&host.path),
    };
    let remove = format!("git -C {path} branch -D {name}");
    Some(format!(
        "note: the check branch could not be deleted on the host. To remove it: ssh {} {}",
        sh_quote(&host.host),
        sh_quote(&remove)
    ))
}

fn with_retry(
    pause: Duration,
    cancel: Option<&AtomicBool>,
    mut f: impl FnMut() -> (RemoteCheck, bool),
) -> RemoteCheck {
    match f() {
        (RemoteCheck::Unavailable(first_err), true) => {
            if !pause.is_zero() && sleep_cancelable(pause, cancel) {
                return RemoteCheck::Cancelled;
            }
            match f() {
                (RemoteCheck::Unavailable(second_err), _) => {
                    if second_err == first_err {
                        RemoteCheck::Unavailable(second_err)
                    } else {
                        RemoteCheck::Unavailable(format!("{second_err} (first try: {first_err})"))
                    }
                }
                (other, _) => other,
            }
        }
        (other, _) => other,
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

fn push_args(host: &AcceptHost, commit: &str, ref_name: &str) -> Vec<String> {
    vec![
        "push".to_string(),
        "--force".to_string(),
        "--no-verify".to_string(),
        "--no-follow-tags".to_string(),
        "--recurse-submodules=no".to_string(),
        "--".to_string(),
        host.git_dest(),
        format!("{commit}:refs/heads/{ref_name}"),
    ]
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
        .args(push_args(host, commit, ref_name));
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
fn run_remote_mode_with_limits(
    host: &AcceptHost,
    path_var: &OsStr,
    mode: &str,
    ref_name: &str,
    subdir: &str,
    script: &str,
    setup_limit: Duration,
    accept_limit: Duration,
    lock_wait_secs: u64,
    cancel: Option<&AtomicBool>,
    on_wait_lock: &mut dyn FnMut(bool),
) -> (RemoteCheck, bool) {
    let nonce = next_nonce();
    let lock_wait = lock_wait_secs.clamp(1, LOCK_WAIT_SECS);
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

    let outcome = match run_ssh_with_stdin(
        cmd,
        payload.as_bytes(),
        &nonce,
        mode == "run",
        setup_limit,
        Duration::from_secs(lock_wait) + setup_limit,
        accept_limit,
        cancel,
        on_wait_lock,
    ) {
        Ok(o) => o,
        Err(e) => {
            return (
                RemoteCheck::Unavailable(format!("could not start ssh: {e}")),
                true,
            )
        }
    };
    let setup_timed_out = outcome.setup_timed_out;
    let check = parse_remote_output(mode, &nonce, outcome);
    let retryable = match &check {
        RemoteCheck::Unavailable(msg) => {
            !setup_timed_out && !msg.starts_with("remote check lock is busy after ")
        }
        _ => false,
    };
    (check, retryable)
}

#[derive(Debug)]
struct SshOutcome {
    exit: Option<i32>,
    stdout: String,
    stderr: String,
    started: bool,
    rc_done: bool,
    setup_timed_out: bool,
    setup_limit_secs: u64,
    timed_out: bool,
    cancelled: bool,
}

fn parse_remote_output(mode: &str, nonce: &str, o: SshOutcome) -> RemoteCheck {
    if o.cancelled {
        if mode == "run" && o.started {
            return RemoteCheck::Ran(Outcome {
                exit: None,
                stdout: strip_internal_markers(cut_at_private_end(&o.stdout, nonce), nonce),
                stderr: o.stderr,
                timed_out: false,
                cancelled: true,
                stalled: false,
            });
        }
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
        if let Some((at, code)) = find_rc_marker(&o.stdout, nonce) {
            let stdout = strip_internal_markers(&o.stdout[..at], nonce);
            if o.timed_out && !o.rc_done {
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
        if o.setup_timed_out {
            return RemoteCheck::Unavailable(format!(
                "remote check could not start before the setup limit ({}s)",
                o.setup_limit_secs
            ));
        }
        if o.timed_out {
            return RemoteCheck::Ran(Outcome {
                exit: None,
                stdout: strip_internal_markers(&o.stdout, nonce),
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
        if o.timed_out || o.setup_timed_out {
            return RemoteCheck::Unavailable(format!("ssh {mode} timed out"));
        }
    }
    // ssh's own message says why; the output would push it out of the tail.
    let said = if o.stderr.trim().is_empty() {
        strip_internal_markers(&o.stdout, nonce)
    } else {
        o.stderr
    };
    let detail = tail(&said, 300).trim().replace('\n', "; ");
    let exit_desc = match o.exit {
        Some(c) => format!("ssh exited {c}"),
        None => "ssh stopped by a signal".to_string(),
    };
    let why = if detail.is_empty() {
        exit_desc
    } else {
        format!("{exit_desc}: {detail}")
    };
    if mode == "run" && o.started {
        return RemoteCheck::Unavailable(format!(
            "connection lost while the check was running: {why}"
        ));
    }
    RemoteCheck::Unavailable(why)
}

fn strip_marker_line(mut s: String, name: &str, nonce: &str) -> String {
    let prefixed = format!("\n__PIPISHRIMP_{name}_{nonce}__\n");
    if s.contains(&prefixed) {
        s = s.replace(&prefixed, "");
    }
    let at_start = format!("__PIPISHRIMP_{name}_{nonce}__\n");
    if let Some(rest) = s.strip_prefix(&at_start) {
        s = rest.to_string();
    }
    s
}

fn strip_internal_markers(s: &str, nonce: &str) -> String {
    let s = strip_marker_line(s.to_string(), "WAITLOCK", nonce);
    let s = strip_marker_line(s, "LOCKED", nonce);
    strip_marker_line(s, "START", nonce)
}

fn cut_at_private_end<'a>(text: &'a str, nonce: &str) -> &'a str {
    let mut end = text.len();
    for prefix in [
        format!("__PIPISHRIMP_RC_{nonce}__:"),
        format!("__PIPISHRIMP_INFRA_{nonce}__:"),
    ] {
        if let Some(pos) = text.find(&prefix) {
            let at = if pos > 0 && text.as_bytes()[pos - 1] == b'\n' {
                pos - 1
            } else {
                pos
            };
            end = end.min(at);
        }
    }
    &text[..end]
}

fn find_rc_marker(text: &str, nonce: &str) -> Option<(usize, i32)> {
    let prefix = format!("__PIPISHRIMP_RC_{nonce}__:");
    for (pos, _) in text.rmatch_indices(&prefix) {
        let after = &text[pos + prefix.len()..];
        let Some(nl) = after.find('\n') else {
            continue;
        };
        let code_raw = &after[..nl];
        if !is_rc_digits(code_raw.as_bytes()) {
            continue;
        }
        let code_str = code_raw.strip_suffix('\r').unwrap_or(code_raw);
        if let Ok(code) = code_str.parse::<i32>() {
            let at = if pos > 0 && text.as_bytes()[pos - 1] == b'\n' {
                pos - 1
            } else {
                pos
            };
            return Some((at, code));
        }
    }
    None
}

fn is_rc_digits(raw: &[u8]) -> bool {
    let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
    !trimmed.is_empty()
        && trimmed != b"-"
        && trimmed
            .strip_prefix(b"-")
            .unwrap_or(trimmed)
            .iter()
            .all(|b| b.is_ascii_digit())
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

#[allow(clippy::too_many_arguments)]
fn run_ssh_with_stdin(
    mut command: Command,
    payload: &[u8],
    nonce: &str,
    watch_run_markers: bool,
    setup_limit: Duration,
    // Takes the place of `setup_limit` while the remote side says it waits for the lock.
    wait_limit: Duration,
    accept_limit: Duration,
    cancel: Option<&AtomicBool>,
    on_wait_lock: &mut dyn FnMut(bool),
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

    let flags = Arc::new(MarkerFlags::new());
    let watch = watch_run_markers.then(|| MarkerWatch::new(nonce, Arc::clone(&flags)));
    let out = spawn_collect(child.stdout.take(), watch);
    let err = spawn_collect(child.stderr.take(), None);
    let mut stdin = child.stdin.take();
    if let Some(pipe) = stdin.as_mut() {
        let _ = pipe.write_all(payload);
        let _ = pipe.flush();
    }

    let connect_start = Instant::now();
    let mut run_start: Option<Instant> = None;
    let mut wait_lock_notified = false;
    let mut start_notified = false;
    let mut locked_at: Option<Instant> = None;
    let mut setup_limit_hit = setup_limit;
    let mut rc_done = false;
    let mut setup_timed_out = false;
    let mut timed_out = false;
    let mut cancelled = false;
    let exit;
    loop {
        if watch_run_markers {
            if !wait_lock_notified && flags.wait_lock_seen.load(Ordering::Acquire) {
                wait_lock_notified = true;
                on_wait_lock(true);
            }
            if locked_at.is_none() && flags.locked_seen.load(Ordering::Acquire) {
                locked_at = Some(Instant::now());
            }
            if run_start.is_none() && flags.start_seen.load(Ordering::Acquire) {
                run_start = Some(Instant::now());
            }
            if wait_lock_notified && !start_notified && run_start.is_some() {
                start_notified = true;
                on_wait_lock(false);
            }
            if flags.rc_seen.load(Ordering::Acquire) {
                // Check finished even if a background child keeps ssh's stdout/stderr open.
                rc_done = true;
                drop(stdin.take());
                exit = wait_for_grace(&mut child, RC_EXIT_GRACE).or_else(|| {
                    kill_child_group(&mut child);
                    child.wait().ok().and_then(|s| s.code())
                });
                break;
            }
        }
        if let Some(status) = child.try_wait()? {
            exit = status.code();
            drop(stdin.take());
            break;
        }
        let cancel_now = cancel.is_some_and(|c| c.load(Ordering::SeqCst));
        let (run_timeout_now, setup_timeout_now) = if watch_run_markers {
            if let Some(started) = run_start {
                (started.elapsed() >= accept_limit, false)
            } else {
                let (since, limit) = match locked_at {
                    Some(at) => (at, setup_limit),
                    None if wait_lock_notified => (connect_start, wait_limit),
                    None => (connect_start, setup_limit),
                };
                setup_limit_hit = limit;
                (false, since.elapsed() >= limit)
            }
        } else {
            (connect_start.elapsed() >= accept_limit, false)
        };
        if cancel_now || run_timeout_now || setup_timeout_now {
            cancelled = cancel_now;
            timed_out = !cancel_now && run_timeout_now;
            setup_timed_out = !cancel_now && setup_timeout_now;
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
    let pipe_wait = if rc_done { RC_PIPE_WAIT } else { PIPE_WAIT };
    let deadline = Instant::now() + pipe_wait;
    let stdout = out.take_until(deadline);
    let stderr = err.take_until(deadline);
    let started = run_start.is_some() || flags.start_seen.load(Ordering::Acquire);
    Ok(SshOutcome {
        exit,
        stdout,
        stderr,
        started,
        rc_done,
        setup_timed_out,
        setup_limit_secs: setup_limit_hit.as_secs(),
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

struct MarkerFlags {
    start_seen: AtomicBool,
    wait_lock_seen: AtomicBool,
    locked_seen: AtomicBool,
    rc_seen: AtomicBool,
}

impl MarkerFlags {
    fn new() -> Self {
        Self {
            start_seen: AtomicBool::new(false),
            wait_lock_seen: AtomicBool::new(false),
            locked_seen: AtomicBool::new(false),
            rc_seen: AtomicBool::new(false),
        }
    }
}

struct MarkerWatch {
    flags: Arc<MarkerFlags>,
    start_token: Vec<u8>,
    wait_token: Vec<u8>,
    locked_token: Vec<u8>,
    rc_prefix: Vec<u8>,
    tail: Vec<u8>,
    at_stream_start: bool,
    max_tail: usize,
}

impl MarkerWatch {
    fn new(nonce: &str, flags: Arc<MarkerFlags>) -> Self {
        let start_token = format!("__PIPISHRIMP_START_{nonce}__\n").into_bytes();
        let wait_token = format!("__PIPISHRIMP_WAITLOCK_{nonce}__\n").into_bytes();
        let locked_token = format!("__PIPISHRIMP_LOCKED_{nonce}__\n").into_bytes();
        let rc_prefix = format!("__PIPISHRIMP_RC_{nonce}__:").into_bytes();
        let max_tail = start_token
            .len()
            .max(wait_token.len())
            .max(locked_token.len())
            .max(rc_prefix.len() + 32)
            + 2;
        Self {
            flags,
            start_token,
            wait_token,
            locked_token,
            rc_prefix,
            tail: Vec::new(),
            at_stream_start: true,
            max_tail,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        for chunk in bytes.chunks(4096) {
            self.tail.extend_from_slice(chunk);
            if !self.flags.wait_lock_seen.load(Ordering::Relaxed)
                && has_marker_line(&self.tail, &self.wait_token, self.at_stream_start)
            {
                self.flags.wait_lock_seen.store(true, Ordering::Release);
            }
            if !self.flags.locked_seen.load(Ordering::Relaxed)
                && has_marker_line(&self.tail, &self.locked_token, self.at_stream_start)
            {
                self.flags.locked_seen.store(true, Ordering::Release);
            }
            if !self.flags.start_seen.load(Ordering::Relaxed)
                && has_marker_line(&self.tail, &self.start_token, self.at_stream_start)
            {
                self.flags.start_seen.store(true, Ordering::Release);
            }
            if !self.flags.rc_seen.load(Ordering::Relaxed)
                && has_rc_line(&self.tail, &self.rc_prefix)
            {
                self.flags.rc_seen.store(true, Ordering::Release);
            }
            if self.tail.len() > self.max_tail {
                let drop_n = self.tail.len() - self.max_tail;
                self.tail.drain(..drop_n);
                self.at_stream_start = false;
            }
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn has_marker_line(buf: &[u8], token: &[u8], at_stream_start: bool) -> bool {
    let mut from = 0;
    while let Some(rel) = find_bytes(&buf[from..], token) {
        let pos = from + rel;
        if (pos == 0 && at_stream_start) || (pos > 0 && buf[pos - 1] == b'\n') {
            return true;
        }
        from = pos + 1;
    }
    false
}

fn has_rc_line(buf: &[u8], prefix: &[u8]) -> bool {
    let mut from = 0;
    while let Some(rel) = find_bytes(&buf[from..], prefix) {
        let pos = from + rel;
        let after = &buf[pos + prefix.len()..];
        if let Some(nl) = after.iter().position(|&b| b == b'\n') {
            if is_rc_digits(&after[..nl]) {
                return true;
            }
        }
        from = pos + 1;
    }
    false
}

fn spawn_collect<R: Read + Send + 'static>(
    pipe: Option<R>,
    mut watch: Option<MarkerWatch>,
) -> Collecting {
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
                        if let Some(w) = watch.as_mut() {
                            w.feed(&tmp[..n]);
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
        assert_eq!(v6.host, "::1");
        assert_eq!(v6.path, "/srv/repo");
        assert_eq!(v6.git_dest(), "[::1]:/srv/repo");

        let user_v6 = AcceptHost::parse("user@[::1]:/srv/repo").unwrap();
        assert_eq!(user_v6.host, "user@::1");
        assert_eq!(user_v6.path, "/srv/repo");
        assert_eq!(user_v6.git_dest(), "user@[::1]:/srv/repo");

        let user_v6_full = AcceptHost::parse("build@[2001:db8::1]:code/repo").unwrap();
        assert_eq!(user_v6_full.host, "build@2001:db8::1");
        assert_eq!(user_v6_full.git_dest(), "build@[2001:db8::1]:code/repo");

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
            "[]:/path",
            "user@[]:/path",
            "@[::1]:/path",
            "[::1]",
            "user@[::1]",
            "user@[::1]:",
            "-user@[::1]:/path",
            "a@b@[::1]:/path",
            "user@[:: 1]:/path",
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
            stdout: "\n__PIPISHRIMP_START_abc__\nboom\n__PIPISHRIMP_RC_abc__:255\n".into(),
            stderr: String::new(),
            started: true,
            rc_done: true,
            setup_timed_out: false,
            setup_limit_secs: 780,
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
            started: false,
            rc_done: false,
            setup_timed_out: false,
            setup_limit_secs: 780,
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
            started: false,
            rc_done: false,
            setup_timed_out: false,
            setup_limit_secs: 780,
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
            stdout: "note: sub missing\n\n__PIPISHRIMP_WAITLOCK_abc__\n\n__PIPISHRIMP_START_abc__\nline1\n\n__PIPISHRIMP_RC_abc__:0\n".into(),
            stderr: String::new(),
            started: true,
            rc_done: true,
            setup_timed_out: false,
            setup_limit_secs: 780,
            timed_out: false,
            cancelled: false,
        };
        match parse_remote_output("run", "abc", ok_trailing) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(0));
                assert_eq!(o.stdout, "note: sub missing\nline1\n");
            }
            other => panic!("expected Ran(0), got {other:?}"),
        }
    }

    #[test]
    fn a_lost_connection_says_what_ssh_said_and_a_kept_branch_is_named() {
        let lost = SshOutcome {
            exit: Some(255),
            stdout: format!(
                "\n__PIPISHRIMP_START_abc__\n{}",
                "test output\n".repeat(100)
            ),
            stderr: "Connection closed by remote host\n".into(),
            started: true,
            rc_done: false,
            setup_timed_out: false,
            setup_limit_secs: 780,
            timed_out: false,
            cancelled: false,
        };
        let check = parse_remote_output("run", "abc", lost);
        match &check {
            RemoteCheck::Unavailable(msg) => assert_eq!(
                msg,
                "connection lost while the check was running: ssh exited 255: \
                 Connection closed by remote host"
            ),
            other => panic!("expected Unavailable, got {other:?}"),
        }

        for (at, dir) in [
            ("box:/srv/my repo", "'/srv/my repo'"),
            ("box:~/my repo", "~/'my repo'"),
        ] {
            let host = AcceptHost::parse(at).unwrap();
            let note = cleanup_note(&host, "relay-check/t1", &check).unwrap();
            let remove = format!("git -C {dir} branch -D relay-check/t1");
            assert!(
                note.ends_with(&format!("ssh 'box' {}", sh_quote(&remove))),
                "{note}"
            );
        }
    }

    #[test]
    fn parse_remote_output_timeout_setup_timeout_and_cancel() {
        let timed_out = SshOutcome {
            exit: None,
            stdout: "\n__PIPISHRIMP_START_abc__\npartial".into(),
            stderr: String::new(),
            started: true,
            rc_done: false,
            setup_timed_out: false,
            setup_limit_secs: 780,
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

        let setup_to = SshOutcome {
            exit: None,
            stdout: String::new(),
            stderr: String::new(),
            started: false,
            rc_done: false,
            setup_timed_out: true,
            setup_limit_secs: 780,
            timed_out: false,
            cancelled: false,
        };
        match parse_remote_output("run", "abc", setup_to) {
            RemoteCheck::Unavailable(msg) => {
                assert!(msg.contains("setup limit"), "{msg}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }

        let cancelled_before_start = SshOutcome {
            exit: None,
            stdout: String::new(),
            stderr: String::new(),
            started: false,
            rc_done: false,
            setup_timed_out: false,
            setup_limit_secs: 780,
            timed_out: false,
            cancelled: true,
        };
        assert!(matches!(
            parse_remote_output("run", "abc", cancelled_before_start),
            RemoteCheck::Cancelled
        ));

        let cancelled_after_start = SshOutcome {
            exit: None,
            stdout: "\n__PIPISHRIMP_START_abc__\nhalfway\n".into(),
            stderr: "warn\n".into(),
            started: true,
            rc_done: false,
            setup_timed_out: false,
            setup_limit_secs: 780,
            timed_out: false,
            cancelled: true,
        };
        match parse_remote_output("run", "abc", cancelled_after_start) {
            RemoteCheck::Ran(o) => {
                assert!(o.cancelled);
                assert_eq!(o.stdout, "halfway\n");
                assert_eq!(o.stderr, "warn\n");
            }
            other => panic!("expected Ran(cancelled), got {other:?}"),
        }
    }

    #[test]
    fn the_lock_wait_is_long_and_the_setup_after_it_has_its_own_limit() {
        assert_eq!(LOCK_WAIT_SECS, 6 * 60 * 60);
        assert_eq!(DEFAULT_SETUP_LIMIT, Duration::from_secs(180));
        let flags = Arc::new(MarkerFlags::new());
        let mut watch = MarkerWatch::new("abc", Arc::clone(&flags));
        watch.feed(b"\n__PIPISHRIMP_WAITLOCK_abc__\n");
        assert!(!flags.locked_seen.load(Ordering::Acquire));
        watch.feed(b"\n__PIPISHRIMP_LOCKED_abc__\n");
        assert!(flags.locked_seen.load(Ordering::Acquire));
        let out = "\n__PIPISHRIMP_LOCKED_abc__\n\n__PIPISHRIMP_START_abc__\nok\n";
        assert_eq!(strip_internal_markers(out, "abc").trim(), "ok");
    }

    #[test]
    fn marker_watch_handles_chunk_boundaries() {
        let flags = Arc::new(MarkerFlags::new());
        let mut watch = MarkerWatch::new("abc123", Arc::clone(&flags));
        watch.feed(b"hello\n__PIPISHRIMP_WAIT");
        assert!(!flags.wait_lock_seen.load(Ordering::Acquire));
        watch.feed(b"LOCK_abc123__\n__PIPISHRIMP_ST");
        assert!(flags.wait_lock_seen.load(Ordering::Acquire));
        assert!(!flags.start_seen.load(Ordering::Acquire));
        watch.feed(b"ART_abc123__\noutput\n__PIPISHRIMP_RC_abc123__:4");
        assert!(flags.start_seen.load(Ordering::Acquire));
        assert!(!flags.rc_seen.load(Ordering::Acquire));
        watch.feed(b"2\n");
        assert!(flags.rc_seen.load(Ordering::Acquire));
    }

    #[cfg(unix)]
    #[test]
    fn push_commit_passes_no_verify_no_follow_tags_and_no_submodules() {
        use std::os::unix::fs::PermissionsExt;
        let rec = tempfile::tempdir().unwrap();
        let local = tempfile::tempdir().unwrap();
        let remote = tempfile::tempdir().unwrap();
        std::fs::write(local.path().join("a.txt"), "hi\n").unwrap();
        pipishrimp_core::external::git(local.path(), &["init", "-q"]);
        pipishrimp_core::external::git(local.path(), &["add", "-A"]);
        pipishrimp_core::external::git(local.path(), &["commit", "-q", "-m", "init"]);
        let sha = pipishrimp_core::external::git(local.path(), &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        pipishrimp_core::external::git(remote.path(), &["init", "-q", "--bare"]);

        let hook_marker = rec.path().join("hook-ran");
        let hook = local.path().join(".git/hooks/pre-push");
        std::fs::write(
            &hook,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", hook_marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let v6_host =
            AcceptHost::parse(&format!("user@[::1]:{}", remote.path().display())).unwrap();
        let v6_args = push_args(&v6_host, &sha, "relay-check/t1");
        assert_eq!(
            v6_args,
            vec![
                "push",
                "--force",
                "--no-verify",
                "--no-follow-tags",
                "--recurse-submodules=no",
                "--",
                &format!("user@[::1]:{}", remote.path().display()),
                &format!("{sha}:refs/heads/relay-check/t1"),
            ]
        );

        let mut cmd = Command::new("git");
        cmd.current_dir(local.path()).args([
            "push",
            "--force",
            "--no-verify",
            "--no-follow-tags",
            "--recurse-submodules=no",
            "--",
            &remote.path().display().to_string(),
            &format!("{sha}:refs/heads/relay-check/t1"),
        ]);
        assert!(cmd.status().unwrap().success());
        assert!(
            !hook_marker.exists(),
            "pre-push hook should not run with --no-verify"
        );
    }

    #[cfg(unix)]
    #[test]
    fn remote_bootstrap_syntax_and_stale_mkdir_lock_recovery() {
        for sh in ["sh", "bash", "dash"] {
            let exists = Command::new("sh")
                .args(["-c", &format!("command -v {sh} >/dev/null 2>&1")])
                .status()
                .is_ok_and(|s| s.success());
            if !exists {
                continue;
            }
            let out = Command::new(sh)
                .args(["-n", "-c", REMOTE_BOOTSTRAP])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{sh} bootstrap syntax error: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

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
        let outcome = run_ssh_with_stdin(
            cmd,
            payload.as_bytes(),
            nonce,
            true,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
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

    #[cfg(unix)]
    #[test]
    fn the_check_worktree_of_a_closed_repository_is_closed_and_gits_errors_are_said() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        pipishrimp_core::external::git(&repo, &["init", "-q"]);
        pipishrimp_core::external::git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        pipishrimp_core::external::git(&repo, &["update-ref", "refs/heads/relay-check/t1", "HEAD"]);
        let wt = tmp.path().join("repo-relay-check");
        let chmod = |path: &Path, mode: u32| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let check = || {
            let nonce = "closed1";
            let payload = format!(
                "{}\nrelay-check/t1\n\ntrue\n__PIPISHRIMP_END_{nonce}__\n",
                repo.display()
            );
            let mut cmd = Command::new("sh");
            cmd.args(["-c", REMOTE_BOOTSTRAP, "_", "run", nonce, "2"]);
            let out = run_ssh_with_stdin(
                cmd,
                payload.as_bytes(),
                nonce,
                true,
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::from_secs(60),
                None,
                &mut |_| {},
            )
            .unwrap();
            parse_remote_output("run", nonce, out)
        };
        chmod(&repo, 0o700);
        assert!(matches!(check(), RemoteCheck::Ran(_)));
        assert_eq!(mode(&wt), 0o700);
        // One made open before is closed.
        chmod(&wt, 0o755);
        assert!(matches!(check(), RemoteCheck::Ran(_)));
        assert_eq!(mode(&wt), 0o700);
        // The setgid bit does not open it.
        chmod(&repo, 0o2700);
        chmod(&wt, 0o755);
        assert!(matches!(check(), RemoteCheck::Ran(_)));
        assert_eq!(mode(&wt), 0o700);
        // An open repository is left as it is.
        chmod(&repo, 0o755);
        chmod(&wt, 0o750);
        assert!(matches!(check(), RemoteCheck::Ran(_)));
        assert_eq!(mode(&wt), 0o750);

        std::fs::write(repo.join(".git/worktrees/repo-relay-check/index.lock"), "").unwrap();
        match check() {
            RemoteCheck::Unavailable(why) => {
                assert!(why.contains("git reset --hard failed"), "{why}");
                assert!(why.contains("index.lock"), "{why}");
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_mkdir_lock_wait_is_counted_in_seconds() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        pipishrimp_core::external::git(&repo, &["init", "-q"]);
        pipishrimp_core::external::git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        // Held by a live process: this one.
        let lock_dir = repo.join(".git/relay-check.lockdir");
        std::fs::create_dir_all(&lock_dir).unwrap();
        std::fs::write(lock_dir.join("pid"), format!("{}\n", std::process::id())).unwrap();
        // A clock that moves 100 s each time it is read.
        let date = tmp.path().join("date");
        std::fs::write(
            &date,
            "#!/bin/sh\nn=$(cat \"$0.n\" 2>/dev/null || echo 0)\necho $((n + 100)) > \"$0.n\"\necho \"$n\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&date, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut path = tmp.path().as_os_str().to_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());

        let nonce = "clock01";
        // The `mkdir` branch, also where `flock` is there.
        let script = REMOTE_BOOTSTRAP.replace("command -v flock", "command -v no-flock");
        let mut child = Command::new("sh")
            .args(["-c", &script, "_", "run", nonce, "150"])
            .env("PATH", path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = format!(
            "{}\nrelay-check/t1\n\ntrue\n__PIPISHRIMP_END_{nonce}__\n",
            repo.display()
        );
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("__PIPISHRIMP_WAITLOCK_clock01__"), "{text}");
        assert!(text.contains("busy after 150s"), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn remote_bootstrap_rejects_subdir_and_recovers_removed_worktree_and_nested_ro_dir() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        std::fs::write(repo.join("sub/a.txt"), "ok\n").unwrap();
        pipishrimp_core::external::git(&repo, &["init", "-q"]);
        pipishrimp_core::external::git(&repo, &["add", "-A"]);
        pipishrimp_core::external::git(&repo, &["commit", "-q", "-m", "init"]);
        let sha = pipishrimp_core::external::git(&repo, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        pipishrimp_core::external::git(&repo, &["update-ref", "refs/heads/relay-check/t1", &sha]);

        // Probe on subdirectory must fail.
        let nonce = "probe01";
        let payload = format!(
            "{}\n\n\n__PIPISHRIMP_END_{nonce}__\n",
            repo.join("sub").display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", REMOTE_BOOTSTRAP, "_", "probe", nonce, "2"]);
        let out = run_ssh_with_stdin(
            cmd,
            payload.as_bytes(),
            nonce,
            false,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
        match parse_remote_output("probe", nonce, out) {
            RemoteCheck::Unavailable(msg) => {
                assert!(
                    msg.contains("root of a git checkout or bare repository"),
                    "{msg}"
                );
            }
            other => panic!("expected Unavailable for subdir, got {other:?}"),
        }

        // First run creates worktree and leaves a nested git repo + read-only untracked dir.
        let wt = tmp.path().join("repo-relay-check");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o555)).unwrap();
        let nonce = "run01";
        let payload = format!(
            "{}\nrelay-check/t1\n\nmkdir -p nested ro/inner && git -C nested init -q && echo x > ro/inner/f && chmod 555 ro/inner ro && ln -s '{}' ro_link\n__PIPISHRIMP_END_{nonce}__\n",
            repo.display(),
            outside.display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", REMOTE_BOOTSTRAP, "_", "run", nonce, "2"]);
        let out = run_ssh_with_stdin(
            cmd,
            payload.as_bytes(),
            nonce,
            true,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
        assert!(
            matches!(parse_remote_output("run", nonce, out), RemoteCheck::Ran(o) if o.exit == Some(0))
        );
        assert!(wt.join("nested/.git").exists());

        // Second run cleans nested .git and read-only dir without following symlink to `outside`.
        let nonce = "run02";
        let payload = format!(
            "{}\nrelay-check/t1\n\ntest ! -e nested && test ! -e ro && test ! -e ro_link\n__PIPISHRIMP_END_{nonce}__\n",
            repo.display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", REMOTE_BOOTSTRAP, "_", "run", nonce, "2"]);
        let out = run_ssh_with_stdin(
            cmd,
            payload.as_bytes(),
            nonce,
            true,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
        match parse_remote_output("run", nonce, out) {
            RemoteCheck::Ran(o) => assert_eq!(o.exit, Some(0), "{}", o.output()),
            other => panic!("expected Ran(0), got {other:?}"),
        }
        // Outside dir mode must remain unchanged (symlink was not followed).
        assert_eq!(
            std::fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
            0o555
        );
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Removing the worktree with rm -rf must recover via `worktree add --force --detach`.
        std::fs::remove_dir_all(&wt).unwrap();
        let nonce = "run03";
        let payload = format!(
            "{}\nrelay-check/t1\n\necho back\n__PIPISHRIMP_END_{nonce}__\n",
            repo.display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", REMOTE_BOOTSTRAP, "_", "run", nonce, "2"]);
        let out = run_ssh_with_stdin(
            cmd,
            payload.as_bytes(),
            nonce,
            true,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
        match parse_remote_output("run", nonce, out) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(0), "{}", o.output());
                assert_eq!(o.stdout, "back\n");
            }
            other => panic!("expected Ran(0), got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn rc_marker_finishes_even_when_background_child_holds_stdout_open() {
        let nonce = "rcfast1";
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "printf '\\n__PIPISHRIMP_START_rcfast1__\\nhello\\n\\n__PIPISHRIMP_RC_rcfast1__:0\\n'; sleep 30 & wait",
        ]);
        let start = Instant::now();
        let out = run_ssh_with_stdin(
            cmd,
            b"",
            nonce,
            true,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "took {:?}",
            start.elapsed()
        );
        match parse_remote_output("run", nonce, out) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(0));
                assert_eq!(o.stdout, "hello\n");
            }
            other => panic!("expected Ran(0), got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn setup_limit_is_separate_from_accept_limit() {
        let nonce = "setup1";
        let mut cmd = Command::new("sh");
        // Sleeps 0.3s before START (longer than accept_limit=0.1s), then runs quickly.
        cmd.args([
            "-c",
            "sleep 0.3; printf '\\n__PIPISHRIMP_START_setup1__\\nok\\n\\n__PIPISHRIMP_RC_setup1__:0\\n'",
        ]);
        let out = run_ssh_with_stdin(
            cmd,
            b"",
            nonce,
            true,
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_millis(100),
            None,
            &mut |_| {},
        )
        .unwrap();
        match parse_remote_output("run", nonce, out) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(0));
                assert!(!o.timed_out);
                assert_eq!(o.stdout, "ok\n");
            }
            other => panic!("expected Ran(0), got {other:?}"),
        }

        let nonce = "setup2";
        let mut cmd = Command::new("sh");
        // Never emits START before setup_limit=0.2s.
        cmd.args(["-c", "sleep 10"]);
        let out = run_ssh_with_stdin(
            cmd,
            b"",
            nonce,
            true,
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
        match parse_remote_output("run", nonce, out) {
            RemoteCheck::Unavailable(msg) => assert!(msg.contains("setup limit"), "{msg}"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn rc_marker_matches_at_any_position_and_cancel_strips_private_markers() {
        let flags = Arc::new(MarkerFlags::new());
        let mut watch = MarkerWatch::new("xyz", Arc::clone(&flags));
        watch.feed(b"out\nbg-noise__PIPISHRIMP_RC_xyz__:7\n");
        assert!(flags.rc_seen.load(Ordering::Acquire));

        let glued = SshOutcome {
            exit: Some(0),
            stdout: "\n__PIPISHRIMP_START_xyz__\nhello\nbg__PIPISHRIMP_RC_xyz__:7\n".into(),
            stderr: String::new(),
            started: true,
            rc_done: true,
            setup_timed_out: false,
            setup_limit_secs: 780,
            timed_out: false,
            cancelled: false,
        };
        match parse_remote_output("run", "xyz", glued) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(7));
                assert_eq!(o.stdout, "hello\nbg");
            }
            other => panic!("expected Ran(7), got {other:?}"),
        }

        for tail_marker in [
            "\n__PIPISHRIMP_RC_xyz__:0\n",
            "bg__PIPISHRIMP_RC_xyz__:0\n",
            "\n__PIPISHRIMP_INFRA_xyz__:remote check was interrupted\n",
            "\n__PIPISHRIMP_RC_xyz__:0",
        ] {
            let cancelled = SshOutcome {
                exit: None,
                stdout: format!("\n__PIPISHRIMP_START_xyz__\nhalfway{tail_marker}"),
                stderr: String::new(),
                started: true,
                rc_done: false,
                setup_timed_out: false,
                setup_limit_secs: 780,
                timed_out: false,
                cancelled: true,
            };
            match parse_remote_output("run", "xyz", cancelled) {
                RemoteCheck::Ran(o) => {
                    assert!(o.cancelled);
                    assert!(!o.stdout.contains("__PIPISHRIMP_"), "{}", o.stdout);
                    assert!(o.stdout.starts_with("halfway"), "{}", o.stdout);
                }
                other => panic!("expected Ran(cancelled), got {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn remote_bootstrap_ignores_shadowing_python_modules_in_run_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            repo.join("signal.py"),
            "raise RuntimeError('shadow signal')\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("types.py"),
            "raise RuntimeError('shadow types')\n",
        )
        .unwrap();
        pipishrimp_core::external::git(&repo, &["init", "-q"]);
        pipishrimp_core::external::git(&repo, &["add", "-A"]);
        pipishrimp_core::external::git(&repo, &["commit", "-q", "-m", "init"]);
        let sha = pipishrimp_core::external::git(&repo, &["rev-parse", "HEAD"])
            .trim()
            .to_string();
        pipishrimp_core::external::git(&repo, &["update-ref", "refs/heads/relay-check/py1", &sha]);

        let nonce = "shadowpy1";
        let payload = format!(
            "{}\nrelay-check/py1\n\necho ran-clean\n__PIPISHRIMP_END_{nonce}__\n",
            repo.display()
        );
        let mut cmd = Command::new("sh");
        cmd.args(["-c", REMOTE_BOOTSTRAP, "_", "run", nonce, "2"]);
        let out = run_ssh_with_stdin(
            cmd,
            payload.as_bytes(),
            nonce,
            true,
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_secs(5),
            None,
            &mut |_| {},
        )
        .unwrap();
        match parse_remote_output("run", nonce, out) {
            RemoteCheck::Ran(o) => {
                assert_eq!(o.exit, Some(0), "{}", o.output());
                assert_eq!(o.stdout, "ran-clean\n");
            }
            other => panic!("expected Ran(0), got {other:?}"),
        }
    }
}
