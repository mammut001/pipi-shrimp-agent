"""Memory and time guard for everything the benchmark starts.

Agents run arbitrary commands in third-party code, and graded tests run the agents' edits. On
2026-12-08 one agent's reproduction (`peekable(infinite generator)[2::-1]`, the very bug of its task)
grew a Python process to 284 GB in two minutes on a 24 GB Mac and froze it.

There is no limit to set: the watchdog reads the machine itself and watches what this process's
descendants hold. The rules match pipishrimp's own guard for agent commands
(`pipishrimp-engine/src/tools/memory_guard.rs`); each needs the machine itself to be short. It stops
the largest descendant when

- they hold over 75% of physical memory and under 25% is left, or
- under 10% is left, they hold 20% or more and they are still growing, or
- they hold 10% or more, have grown for 2 s while available memory fell, and at that rate what is
  left lasts under 5 s (one big allocation that then stays flat is not a runaway).

Measured: per process, private memory (on macOS the physical footprint, compressed pages included;
elsewhere RSS); for the machine, what the kernel can hand out without squeezing anyone's private
memory (macOS: free + purgeable + file-backed pages from `vm_stat`; Linux: MemAvailable), so a
runaway's own pages never count as available. Every kill is printed and appended to the log file
given to `start`.
"""
import ctypes, os, platform, signal, subprocess, threading, time

KIB = 1024
WINDOW = 2.0  # seconds of growth before the growth rules may stop anything
_lock = threading.Lock()
_kills = []
_started = False

try:
    _libproc = ctypes.CDLL("/usr/lib/libproc.dylib") if platform.system() == "Darwin" else None
except OSError:
    _libproc = None


def machine_memory():
    """(total_bytes, available_bytes) of this machine, or None when unknown."""
    try:
        if platform.system() == "Darwin":
            total = int(subprocess.run(["sysctl", "-n", "hw.memsize"], capture_output=True, text=True).stdout)
            text = subprocess.run(["vm_stat"], capture_output=True, text=True).stdout
            page = int(text.split("page size of ")[1].split()[0])
            pages = {}
            for line in text.splitlines()[1:]:
                k, _, v = line.partition(":")
                v = v.strip().rstrip(".")
                if v.isdigit():
                    pages[k.strip()] = int(v)
            avail = sum(pages.get(k, 0) for k in
                        ("Pages free", "Pages speculative", "Pages purgeable", "File-backed pages")) * page
            return total, min(avail, total)
        info = {}
        for line in open("/proc/meminfo"):
            k, v = line.split(":", 1)
            info[k] = int(v.split()[0]) * KIB
        return info["MemTotal"], info["MemAvailable"]
    except Exception:
        return None


def verdict(held, available, total, start=None):
    """Why the descendants must give memory back, or None. `start` is (seconds_ago, held,
    available) at the start of growth that has gone on since, or None."""
    gb = lambda b: f"{b / 1024 ** 3:.1f} GB"
    dt, start_held, start_avail = start if start else (0, held, available)
    grew = held - start_held if dt >= WINDOW else 0
    rate = grew / dt if dt >= WINDOW else 0
    if held > 0.75 * total and available < 0.25 * total:
        return f"they held {gb(held)} of this machine's {gb(total)} with {gb(available)} left"
    if available < 0.10 * total and held >= 0.20 * total and grew >= 0.02 * total:
        return f"the machine had {gb(available)} left of {gb(total)} and they held {gb(held)}, still growing"
    if held >= 0.10 * total and available < start_avail and rate > 0 and available / rate < 5:
        return f"they held {gb(held)}, growing {gb(rate)}/s, with {gb(available)} left"
    return None


def footprint(pid, rss):
    """Private memory of a process: the macOS physical footprint (compressed pages included), else RSS."""
    if _libproc is None:
        return rss
    info = (ctypes.c_uint64 * 40)()  # rusage_info_v2; ri_phys_footprint is the 10th u64
    if _libproc.proc_pid_rusage(pid, 2, ctypes.byref(info)) != 0:
        return rss
    return info[9] or rss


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


def _kill(pid, held, args, why, log):
    try:
        os.kill(pid, signal.SIGKILL)
    except OSError:
        return
    line = f"{time.strftime('%H:%M:%S')} killed pid {pid} ({held / 1024 ** 3:.1f} GB; {why}): {args[:300]}"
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
        history = []  # (time, held, available)
        while True:
            try:
                mem = memory()
                if mem:
                    total, available = mem
                    procs = _table()
                    mine = [(p, footprint(p, procs[p][1]), procs[p][2]) for p in _descendants(procs, me) if p in procs]
                    now = time.time()
                    held = sum(m[1] for m in mine)
                    # The start of growth still going on: back from now while every step grew.
                    start_t, start_held, start_avail = now, held, available
                    for t, h, a in reversed(history):
                        if h < start_held:
                            start_t, start_held, start_avail = t, h, a
                        else:
                            break
                    why = verdict(held, available, total, (now - start_t, start_held, start_avail))
                    if why and mine:
                        pid, size, args = max(mine, key=lambda m: m[1])
                        _kill(pid, size, args, why, log)
                        history = []
                    else:
                        history = [h for h in history if now - h[0] < WINDOW * 3] + [(now, held, available)]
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
