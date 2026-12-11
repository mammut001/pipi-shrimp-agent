#!/usr/bin/env python3
"""Run `pipishrimp run` on benchmark tasks with the real API and report pass rate, requests and cost.

    bench.py --bin $(which pipishrimp) --models claude-haiku-5-5,claude-sonnet-5-5 --reps 3 \
             --tasks easy,hard --out /tmp/bench-1
    bench.py ... --real tasks/real.jsonl --python /path/to/venv/bin/python      # real repository tasks
    bench.py ... --variant default= --variant minimal=PIPISHRIMP_HARNESS=bash    # compare settings
    bench.py ... --variant off= --variant orch= --variant-args "orch=--orchestrate --worker-model claude-haiku-5-5"
    bench.py ... --real hard.jsonl --hidden-tests --agents pipishrimp,claude      # against Claude Code

With --hidden-tests the agent sees only the issue text and the test command for the whole tests
directory, not the failing test; afterwards the commit's own test files are put back and run (how
SWE-bench grades). No acceptance command is given to any agent then, so neither can retry against it.
`--agents claude` runs Claude Code (`claude -p`, your own login) with user settings, MCP servers, slash
commands and Chrome off; its requests and cost are the ones it reports itself (num_turns, total_cost_usd).

What is measured (per run): the acceptance result (re-checked here, not taken from the agent), requests,
and the cost computed from the provider's own usage numbers (PIPISHRIMP_USAGE_LOG), not from the CLI's
estimate. Every run uses its own temporary config and data directory, so the real database is never
touched; the signed binary reads the API key from the keychain, so do not point this at an unsigned
dev build. Costs real money: a run of the easy set on Haiku is a few cents, Opus costs several times more.
"""
import argparse, json, os, random, re, shutil, statistics as st, subprocess, sys, tempfile, threading, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import synthetic  # noqa: E402
import guard  # noqa: E402

PRICING = os.environ.get("BENCH_PRICING") or os.path.expanduser("~/Library/Application Support/pipi-shrimp-agent/model_pricing.json")


def price_of(model):
    """USD per million tokens (input, output, cache read, cache write 5m) from the CLI's own price table."""
    table = json.load(open(PRICING))["models"]
    base = re.sub(r"-(\d)-(\d)$", r"-\1.\2", model)       # claude-sonnet-5-5 -> claude-sonnet-5.5
    for key in (f"anthropic/{base}", base, model):
        if key in table:
            p = table[key]
            return p["in"], p["out"], p.get("cache_read") or p["in"], p.get("cache_write") or p["in"]
    raise SystemExit(f"no price for {model} in {PRICING}")


def usage_rows(path):
    """One row per request: plain input, cache write (+ its 1h part), cache read, output, thinking."""
    rows, cc, model = [], {}, None
    if not os.path.exists(path):
        return rows
    for line in open(path):
        try:
            j = json.loads(line)
        except ValueError:
            continue
        u = j["usage"]
        if j["kind"] == "start":
            cc = u.get("cache_creation") or {}
            model = j.get("model")  # the answering model (a worker's may differ from the run's)
        elif j["kind"] == "delta":
            rows.append(dict(inp=u.get("input_tokens", 0), cw=u.get("cache_creation_input_tokens", 0),
                             cw1=cc.get("ephemeral_1h_input_tokens", 0), cr=u.get("cache_read_input_tokens", 0),
                             out=u.get("output_tokens", 0),
                             think=(u.get("output_tokens_details") or {}).get("thinking_tokens", 0), model=model))
    return rows


def cost_of(model, rows):
    """Each request at the price of the model that answered it (the run's model when not logged)."""
    total = 0.0
    for r in rows:
        try:
            i, o, cr, cw = price_of(re.sub(r"-\d{8}$", "", r.get("model") or model))
        except SystemExit:  # an answering model the price table does not know: the run's model
            i, o, cr, cw = price_of(model)
        total += r["inp"] * i + (r["cw"] - r["cw1"]) * cw + r["cw1"] * i * 2 + r["cr"] * cr + r["out"] * o
    return total / 1e6


def real_task(spec, workdir, python, cache, hidden=False):
    """The parent tree of a bug-fix commit, without git history, plus the commit's test changes.
    Hidden: the test changes are applied only when grading."""
    name = spec["name"]
    clone = os.path.join(cache, name)
    os.makedirs(workdir, exist_ok=True)
    arch = subprocess.Popen(["git", "archive", spec["parent"]], cwd=clone, stdout=subprocess.PIPE)
    subprocess.run(["tar", "-x", "-C", workdir], stdin=arch.stdout, check=True)
    arch.wait()
    files = " ".join(spec["test_files"])
    pp = spec.get("pythonpath", ".")
    cmd = f"PYTHONPATH={pp} {python} -m pytest -q -x -p no:cacheprovider {files}"
    if hidden:
        tests_dir = spec.get("tests_dir") or os.path.dirname(spec["test_files"][0]) or "."
        prompt = (f"This is the source of the Python library {name}. Here is a bug report:\n\n{spec['issue']}\n\n"
                  f"Fix the bug in the library source. The tests are in {tests_dir}/; run them with: "
                  f"PYTHONPATH={pp} {python} -m pytest -q -p no:cacheprovider {tests_dir}. "
                  f"A test you cannot see will check the fix.")

        def grade(d):
            # The commit's own versions of its test files, whatever the agent did to them.
            for f in spec["test_files"]:
                body = subprocess.run(["git", "show", f"{spec['commit']}:{f}"], cwd=clone, capture_output=True).stdout
                os.makedirs(os.path.dirname(os.path.join(d, f)) or d, exist_ok=True)
                open(os.path.join(d, f), "wb").write(body)
            # The hidden tests run the agent's edits: guarded like the agent itself.
            return guard.run(cmd, 300, shell=True, cwd=d, stdin=subprocess.DEVNULL)[0] == 0
        return prompt, [], grade
    patch = os.path.join(os.path.dirname(workdir), "test.patch")
    open(patch, "w").write(spec["test_patch"])
    subprocess.run(["git", "apply", "--whitespace=nowarn", patch], cwd=workdir, check=True)
    prompt = (f"This is the source of the Python library {name}. The test(s) {files} currently fail. "
              f"Here is the report of the problem:\n\n{spec['issue']}\n\n"
              f"Fix the bug in the library source so the failing test passes. Do not change the tests. "
              f"Run the tests with: {cmd}")
    return prompt, [cmd]


def run_claude(a, model, prompt, work, timeout):
    """Claude Code headless on the same task; requests and cost as it reports them."""
    cmd = [a.claude_bin, "-p", prompt, "--model", model, "--output-format", "json",
           "--permission-mode", "acceptEdits", "--allowedTools", "Bash,Read,Edit,Write,Glob,Grep",
           "--setting-sources", "project", "--strict-mcp-config", "--disable-slash-commands",
           "--no-session-persistence", "--no-chrome"]
    env = dict(os.environ)
    for k in ("ANTHROPIC_API_KEY", "OPENAI_API_KEY"):
        env.pop(k, None)
    rc, out, err = guard.run(cmd, timeout, cwd=work, env=env, stdin=subprocess.DEVNULL)
    if rc == 124:
        return 124, "timeout\n" + out + "\n--stderr--\n" + err, None
    try:
        j = json.loads(out.strip().splitlines()[-1]) if out.strip() else {}
    except ValueError:
        j = {}
    return rc, out + "\n--stderr--\n" + err, j


def d_of(a, job):
    model, variant, _, tid, rep, _, agent = job
    return os.path.join(a.out, "runs", f"{agent}__{variant}__{model}__{tid}__{rep}")


def run_one(a, job):
    model, variant, env_extra, tid, rep, maker, agent = job
    d = d_of(a, job)
    shutil.rmtree(d, ignore_errors=True)
    for x in ("cfg", "data", "work"):
        os.makedirs(os.path.join(d, x))
    open(os.path.join(d, "cfg", "config.toml"), "w").write(f'provider = "anthropic"\nmodel = "{model}"\n')
    made = maker(os.path.join(d, "work"))
    prompt, accept = made[0], made[1]
    grade = made[2] if len(made) > 2 else None
    work = os.path.join(d, "work")
    if agent == "claude":
        t0 = time.time()
        rc, out, j = run_claude(a, model, prompt, work, a.timeout)
        open(os.path.join(d, "out.txt"), "w").write(out)
        ok = grade(work) if grade else all(
            guard.run(c, 300, shell=True, cwd=work, stdin=subprocess.DEVNULL)[0] == 0 for c in accept)
        j = j or {}
        return dict(agent=agent, model=model, variant=variant, task=tid, rep=rep, exit=rc, accepted=ok,
                    secs=round(time.time() - t0, 1), requests=j.get("num_turns", 0),
                    out_tokens=(j.get("usage") or {}).get("output_tokens", 0), cost=j.get("total_cost_usd"),
                    infra=infra_error(out) if rc != 0 else None)
    log = os.path.join(d, "usage.log")
    cmd = [a.bin, "run", prompt, "--model", model, "--no-context-files", "--no-plugins", "--offline", "--max-rounds", str(a.max_rounds)]
    cmd += a.extra_args.get(variant, [])
    for c in accept:
        cmd += ["--accept", c]
    env = dict(os.environ, PIPISHRIMP_CONFIG_DIR=os.path.join(d, "cfg"), PIPI_SHRIMP_DATA_DIR=os.path.join(d, "data"),
               PIPISHRIMP_USAGE_LOG=log, **env_extra)
    # macOS reads the key from the keychain, so the environment is cleared; BENCH_KEEP_API_KEY=1
    # (a machine without a keychain, e.g. a Linux VPS) passes the key in the environment instead.
    if not os.environ.get("BENCH_KEEP_API_KEY"):
        for k in ("ANTHROPIC_API_KEY", "OPENAI_API_KEY"):
            env.pop(k, None)
    t0 = time.time()
    rc, out, err = guard.run(cmd, a.timeout, cwd=os.path.join(d, "work"), env=env, stdin=subprocess.DEVNULL)
    out = ("timeout\n" if rc == 124 else "") + out + "\n--stderr--\n" + err
    open(os.path.join(d, "out.txt"), "w").write(out)
    ok = grade(work) if grade else all(
        guard.run(c, 300, shell=True, cwd=work, stdin=subprocess.DEVNULL)[0] == 0 for c in accept)
    rows = usage_rows(log)
    return dict(agent=agent, model=model, variant=variant, task=tid, rep=rep, exit=rc, accepted=ok, secs=round(time.time() - t0, 1),
                requests=len(rows), out_tokens=sum(r["out"] for r in rows), cost=cost_of(model, rows) if rows else None,
                infra=infra_error(out) if rc != 0 else None)


# A run cut short by the provider, not by the agent: it says nothing about the agent and is left out of
# results. Billing and authentication failures stop the whole bench (every later run would fail the same way:
# on 2026-12-11 an exhausted credit balance turned 166 of 312 runs into fake failures).
INFRA = (("billing", ("purchase credits", "out of credit", "credit balance is too low")),
         ("auth", ("authentication_error", "invalid x-api-key")),
         ("overloaded", ("overloaded_error",)))


def infra_error(out):
    low = out.lower()
    return next((kind for kind, pats in INFRA if any(p in low for p in pats)), None)


def summarize(results):
    bad = [r for r in results if r.get("infra")]
    if bad:
        print(f"\n{len(bad)} runs left out: cut short by the provider ({', '.join(sorted({r['infra'] for r in bad}))})")
    results = [r for r in results if not r.get("infra")]
    if not results:
        return
    groups = {}
    for r in results:
        groups.setdefault((r.get("agent", "pipishrimp"), r["model"], r["variant"]), []).append(r)
    print(f"\n{'agent':11} {'model':20} {'variant':12} {'runs':>4} {'passed':>10} {'req/run':>7} {'out tok':>8} {'$/run':>8} {'secs':>6}")
    for (ag, m, v), xs in sorted(groups.items()):
        ok = sum(r["accepted"] for r in xs)
        costs = [r["cost"] for r in xs if r["cost"] is not None]
        print(f"{ag:11} {m:20} {v:12} {len(xs):>4} {ok:>4}/{len(xs):<4}({100*ok//len(xs):>3}%) {st.mean(r['requests'] for r in xs):>5.1f} "
              f"{st.mean(r['out_tokens'] for r in xs):>8.0f} {st.mean(costs) if costs else float('nan'):>8.4f} {st.mean(r['secs'] for r in xs):>6.1f}")
    by_task = {}
    for r in results:
        by_task.setdefault(r["task"], []).append(r["accepted"])
    print("\nper task (passed/runs, all models and variants):")
    print("  " + "  ".join(f"{t}={sum(v)}/{len(v)}" for t, v in sorted(by_task.items())))


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", required=True, help="the signed pipishrimp binary")
    ap.add_argument("--models", default="claude-haiku-5-5")
    ap.add_argument("--tasks", default=None, help="comma list of: easy, hard, long, or task names (default: easy; none with --real)")
    ap.add_argument("--real", help="JSON-lines file of real tasks made by mine.py")
    ap.add_argument("--python", help="python with pytest, for the real tasks")
    ap.add_argument("--cache", default=os.environ.get("BENCH_CACHE", os.path.expanduser("~/.cache/pipishrimp-bench")))
    ap.add_argument("--variant", action="append", default=[], help="name=ENV=val,ENV2=val2 (empty value list = defaults)")
    ap.add_argument("--variant-args", action="append", default=[],
                    help="name=ARGS: extra `pipishrimp run` arguments for that variant (shell-quoted)")
    ap.add_argument("--reps", type=int, default=1)
    ap.add_argument("--parallel", type=int, default=4)
    ap.add_argument("--max-rounds", type=int, default=40)
    ap.add_argument("--timeout", type=int, default=600)
    ap.add_argument("--out", required=True)
    ap.add_argument("--agents", default="pipishrimp", help="comma list of: pipishrimp, claude")
    ap.add_argument("--claude-bin", default="claude")
    ap.add_argument("--hidden-tests", action="store_true", help="real tasks: hide the failing test, grade with it afterwards")
    ap.add_argument("--split", help="real tasks: only this split (dev or holdout, set by select_tasks.py)")
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    # Agents run arbitrary commands in third-party code: never without the memory watchdog,
    # which judges from this machine's own memory (no limit to set).
    guard.start(log=os.path.join(a.out, "guard.log"))

    import shlex
    a.extra_args = {}
    for v in a.variant_args:
        name, _, rest = v.partition("=")
        a.extra_args[name] = shlex.split(rest)
    variants = []
    for v in a.variant or ["default="]:
        name, _, rest = v.partition("=")
        variants.append((name or "default", dict(kv.split("=", 1) for kv in rest.split(",") if "=" in kv)))
    tasks = []
    groups = {"easy": synthetic.EASY, "hard": synthetic.HARD, "long": synthetic.LONG}
    for t in (a.tasks if a.tasks is not None else ("" if a.real else "easy")).split(","):
        t = t.strip()
        if t in groups:
            tasks += groups[t]
        elif t:
            tasks += [x for g in groups.values() for x in g if x[0] == t]
    if a.real:
        if not a.python:
            sys.exit("--real needs --python (a python with pytest installed)")
        for line in open(a.real):
            spec = json.loads(line)
            if a.split and spec.get("split") != a.split:
                continue
            if spec.get("excluded"):  # found unfair after selection (see EXPERIMENTS.md); kept for the record
                continue
            tasks.append((spec["id"], (lambda s: lambda d: real_task(s, d, a.python, a.cache, a.hidden_tests))(spec)))
    if not tasks:
        sys.exit("no tasks selected")

    jobs = [(m, vn, ve, tid, r, mk, ag) for ag in a.agents.split(",") for m in a.models.split(",") for vn, ve in variants
            for tid, mk in tasks for r in range(a.reps)]
    random.Random(1).shuffle(jobs)
    os.makedirs(a.out, exist_ok=True)
    print(f"{len(jobs)} runs ({len(tasks)} tasks x {len(variants)} variants x {len(a.models.split(','))} models x "
          f"{len(a.agents.split(','))} agents x {a.reps} reps)", flush=True)
    results, lock, sem = [], threading.Lock(), threading.Semaphore(a.parallel)
    stop = threading.Event()

    def work(j):
        with sem:
            if stop.is_set():
                return
            r = run_one(a, j)
            first_stop = r.get("infra") in ("billing", "auth") and not stop.is_set()
            if first_stop:
                stop.set()
        with lock:
            results.append(r)
            open(os.path.join(a.out, "results.jsonl"), "a").write(json.dumps(r) + "\n")
            state = f"PROVIDER ERROR ({r['infra']})" if r.get("infra") else ("ok" if r["accepted"] else "FAILED")
            print(f"  {len(results):>3}/{len(jobs)} {r['agent']}/{r['variant']}/{r['model']}/{r['task']} {state} ${r['cost'] or 0:.4f}", flush=True)
            if first_stop:
                print(f"stopping: the provider refused the run ({r['infra']}); see {d_of(a, j)}/out.txt", flush=True)

    ts = [threading.Thread(target=work, args=(j,)) for j in jobs]
    [t.start() for t in ts]
    [t.join() for t in ts]
    summarize(results)
    if stop.is_set():
        print(f"stopped early: {len(jobs) - len(results)} runs not started", flush=True)
        sys.exit(2)


if __name__ == "__main__":
    main()
