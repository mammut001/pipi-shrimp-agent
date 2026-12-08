"""Memory and time guard for everything the benchmark starts.

Agents run arbitrary commands in third-party code, and graded tests run the agents' edits. On
2026-12-08 one agent's reproduction (`peekable(infinite generator)[2::-1]`, the very bug of its task)
grew a Python process to 284 GB in two minutes on a 24 GB Mac and froze it.

There is no fixed limit to set: the watchdog reads the machine itself (physical memory and how much
is still available) and watches what this process's descendants hold and how fast that grows. It
stops the largest descendant when

- they hold more than 75% of physical memory, or
- the machine has less than 10% available and they hold at least 20% (they are the cause), or
- they hold at least 10% and, at the growth they kept up over the last 2 seconds or more, available
  memory runs out within 5 s (one big allocation that then stays flat is not a runaway).

macOS enforces no address-space limit, so it polls `ps`. Every kill is printed and appended to the
log file given to `start`.
"""
import os, platform, signal, subprocess, threading, time

KIB = 1024
WINDOW = 2.0  # seconds of growth before the growth rule may stop anything
_lock = threading.Lock()
_kills = []
_started = False


def machine_memory():
    """(total_bytes, available_bytes) of this machine, or None when unknown."""
    try:
        if platform.system() == "Darwin":
            total = int(subprocess.run(["sysctl", "-n", "hw.memsize"], capture_output=True, text=True).stdout)
            level = int(subprocess.run(["sysctl", "-n", "kern.memorystatus_level"], capture_output=True,
                                       text=True).stdout)  # percent of memory available
            return total, total * level // 100
        info = {}
        for line in open("/proc/meminfo"):
            k, v = line.split(":", 1)
            info[k] = int(v.split()[0]) * KIB
        return info["MemTotal"], info["MemAvailable"]
    except Exception:
        return None


def verdict(held, prev_held, dt, total, available):
    """`prev_held` is what they held `dt` seconds ago (the start of the growth window)."""
    """Why the descendants must give memory back, or None. All relative to this machine."""
    gb = lambda b: f"{b / 1024 ** 3:.1f} GB"
    if held > 0.75 * total:
        return f"they held {gb(held)} of this machine's {gb(total)} (over 75%)"
    if available < 0.10 * total and held >= 0.20 * total:
        return f"the machine had {gb(available)} left of {gb(total)} and they held {gb(held)}"
    rate = (held - prev_held) / dt if dt >= WINDOW else 0
    if held >= 0.10 * total and rate > 0 and available / rate < 5:
        return f"they held {gb(held)}, growing {gb(rate)}/s, with {gb(available)} left"
    return None


def _table():
    """{pid: (ppid, rss_bytes, args)} for every process."""
    out = subprocess.run(["ps", "-A", "-o", "pid=,ppid=,rss=,args="], capture_output=True, text=True).stdout
    procs = {}
    for line in out.splitlines():
        parts = line.split(None, 3)
        if len(parts) < 3:
            continue
        try:
            procs[int(parts[0])] = (int(parts[1]), int(parts[2]) * KIB, parts[3] if len(parts) > 3 else "")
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
    line = f"{time.strftime('%H:%M:%S')} killed pid {pid} ({rss / 1024 ** 3:.1f} GB; {why}): {args[:300]}"
    with _lock:
        _kills.append(line)
    print("  [guard] " + line, flush=True)
    if log:
        with open(log, "a") as f:
            f.write(line + "\n")


def start(log=None, interval=0.5, memory=machine_memory):
    """Start the watchdog over this process's descendants (once per process). `memory` returns
    (total, available) in bytes; tests pass a small fake machine."""
    global _started
    if _started:
        return
    _started = True
    me = os.getpid()

    def loop():
        history = []  # (time, held), the last WINDOW seconds and one sample before
        while True:
            try:
                mem = memory()
                if mem:
                    total, available = mem
                    procs = _table()
                    mine = [(p, procs[p][1], procs[p][2]) for p in _descendants(procs, me) if p in procs]
                    now = time.time()
                    held = sum(m[1] for m in mine)
                    # The oldest sample at least WINDOW ago: growth must be sustained.
                    old = [h for h in history if now - h[0] >= WINDOW]
                    start_t, start_held = old[-1] if old else (now, held)
                    # Growth counts only while it kept going: a flat or falling sample in the
                    # window resets the start (one big allocation is not a runaway).
                    recent = [h for h in history if h[0] > start_t] + [(now, held)]
                    if any(b[1] <= a[1] for a, b in zip(recent, recent[1:])):
                        start_t, start_held = now, held
                    why = verdict(held, start_held, now - start_t, total, available)
                    if why and mine:
                        pid, rss, args = max(mine, key=lambda m: m[1])
                        _kill(pid, rss, args, why, log)
                        held -= rss
                        history = []
                    history = [h for h in history if now - h[0] < WINDOW + interval * 2] + [(now, held)]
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
