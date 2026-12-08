"""Memory and time guard for everything the benchmark starts.

Agents run arbitrary commands in third-party code, and graded tests run the agents' edits. On
2026-12-08 one agent's reproduction (`peekable(infinite generator)[2::-1]`, the very bug of its task)
grew a Python process to 284 GB in two minutes on a 24 GB Mac and froze it. macOS has no working
RLIMIT_AS, so a watchdog thread polls `ps` and kills:

- any descendant of this process whose resident memory passes the per-process limit, and
- the largest descendant while all of them together pass the total limit.

Every kill is printed and appended to the log file given to `start`.
"""
import os, signal, subprocess, threading, time

GB = 1024 * 1024  # ps reports RSS in KiB

_lock = threading.Lock()
_kills = []
_started = False


def _table():
    """{pid: (ppid, rss_kib, args)} for every process."""
    out = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,rss=,args="], capture_output=True, text=True).stdout
    procs = {}
    for line in out.splitlines():
        parts = line.split(None, 3)
        if len(parts) < 3:
            continue
        try:
            procs[int(parts[0])] = (int(parts[1]), int(parts[2]), parts[3] if len(parts) > 3 else "")
        except ValueError:
            continue
    return procs


def _descendants(procs, root):
    children = {}
    for pid, (ppid, _, _) in procs.items():
        children.setdefault(ppid, []).append(pid)
    out, stack = [], list(children.get(root, []))
    while stack:
        pid = stack.pop()
        out.append(pid)
        stack.extend(children.get(pid, []))
    return out


def _kill(pid, rss, args, why, log):
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        return
    line = f"{time.strftime('%H:%M:%S')} killed pid {pid} ({rss / GB:.1f} GB, {why}): {args[:300]}"
    with _lock:
        _kills.append(line)
    print("  [guard] " + line, flush=True)
    if log:
        with open(log, "a") as f:
            f.write(line + "\n")


def start(per_process_gb=3.0, total_gb=10.0, log=None, interval=0.5):
    """Start the watchdog over this process's descendants (once per process)."""
    global _started
    if _started:
        return
    _started = True
    me, per, total = os.getpid(), per_process_gb * GB, total_gb * GB

    def loop():
        while True:
            try:
                procs = _table()
                mine = [(p, procs[p][1], procs[p][2]) for p in _descendants(procs, me) if p in procs]
                for pid, rss, args in mine:
                    if rss > per:
                        _kill(pid, rss, args, f"over {per_process_gb:g} GB", log)
                alive = [m for m in mine if m[1] <= per]
                while alive and sum(m[1] for m in alive) > total:
                    pid, rss, args = max(alive, key=lambda m: m[1])
                    _kill(pid, rss, args, f"all together over {total_gb:g} GB", log)
                    alive = [m for m in alive if m[0] != pid]
            except Exception as e:  # the watchdog must never die silently
                print(f"  [guard] error: {e}", flush=True)
            time.sleep(interval)

    threading.Thread(target=loop, daemon=True, name="memory-guard").start()


def kills():
    with _lock:
        return list(_kills)


def run(cmd, timeout, **kw):
    """subprocess.run with its own process group, killed as a whole on timeout (no orphans
    keep running). Returns (returncode, stdout, stderr); 124 on timeout."""
    p = subprocess.Popen(cmd, start_new_session=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kw)
    try:
        out, err = p.communicate(timeout=timeout)
        rc = p.returncode
    except subprocess.TimeoutExpired:
        rc = 124
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except OSError:
            pass
        out, err = p.communicate()
    finally:
        # Whatever the run left behind in its group (background jobs) goes too.
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except OSError:
            pass
    dec = lambda b: b.decode("utf8", "replace") if isinstance(b, bytes) else (b or "")
    return rc, dec(out), dec(err)
