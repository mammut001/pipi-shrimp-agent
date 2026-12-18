#!/usr/bin/env python3
"""Spec-adequacy gate for mined tasks (the check SWE-bench Verified does by hand): is the hidden test
fair to an agent that sees only the issue? Each task is judged --votes times by `pipishrimp run` (read-only,
no project files) on a cheap model; a task is kept when a majority says "ok".

    adequacy.py --bin $(which pipishrimp) --model claude-haiku-5-5 pool.jsonl > judged.jsonl

Verdicts:
  ok              a fix that does what the issue asks would pass the test
  underspecified  the test needs names, signatures, messages or behaviour the issue does not state or imply
  unrelated       the test checks something other than the issue's problem
Output: the input tasks with `adequacy` (verdict counts, reasons) added; keep/drop is decided by the caller.
"""
import argparse, collections, concurrent.futures as cf, json, os, re, subprocess, sys, tempfile

PROMPT = """You are checking whether a benchmark task is fair. A coding agent will get ONLY the issue below and the
repository at the commit before the fix (no tests, no git history). Afterwards the hidden test changes below are
applied and run; the agent passes if they pass. The real fix is shown so you can see what it took.

Answer whether an agent that resolves the issue as written, in a reasonable way, would pass the hidden tests:
- "ok": yes; whatever the tests check follows from the issue (an engineer reading it, and the code, would do it).
- "underspecified": no; the tests need specific names, parameters, error types or messages, output formats or
  extra behaviour that the issue neither states nor clearly implies, so a reasonable fix could fail.
- "unrelated": the tests check something other than the issue's problem.
Do not use any tools. End your answer with exactly one line of JSON: {{"verdict": "ok|underspecified|unrelated", "reason": "<one sentence>"}}

=== ISSUE ===
{issue}

=== HIDDEN TEST CHANGES ===
{tests}

=== REAL FIX (source) ===
{fix}
"""


def gold_patch(task, cache):
    clone = os.path.join(cache, task["name"])
    tf = task["test_files"]
    p = subprocess.run(["git", "diff", task["parent"], task["commit"], "--", ".", *[f":(exclude){f}" for f in tf]],
                       cwd=clone, capture_output=True, text=True)
    return p.stdout


def judge(a, task, fix, i):
    with tempfile.TemporaryDirectory() as d:
        for x in ("cfg", "data", "work"):
            os.makedirs(os.path.join(d, x))
        open(os.path.join(d, "cfg", "config.toml"), "w").write(f'provider = "anthropic"\nmodel = "{a.model}"\n')
        env = dict(os.environ, PIPISHRIMP_CONFIG_DIR=os.path.join(d, "cfg"), PIPI_SHRIMP_DATA_DIR=os.path.join(d, "data"))
        prompt = PROMPT.format(issue=task["issue"][:6000], tests=task["test_patch"][:12000], fix=fix[:12000])
        p = subprocess.run([a.bin, "run", "-", "--model", a.model, "--permission-mode", "allow-read-only", "-q",
                            "--no-context-files", "--no-plugins", "--offline", "--max-rounds", "2"],
                           input=prompt, capture_output=True, text=True, cwd=os.path.join(d, "work"), env=env, timeout=300)
        for line in reversed(p.stdout.strip().splitlines()):
            m = re.search(r"\{.*\"verdict\".*\}", line)
            if m:
                try:
                    j = json.loads(m.group(0))
                    if j.get("verdict") in ("ok", "underspecified", "unrelated"):
                        return j
                except ValueError:
                    pass
        return {"verdict": "error", "reason": (p.stdout + p.stderr)[-300:]}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("pool")
    ap.add_argument("--bin", required=True)
    ap.add_argument("--model", default="claude-haiku-5-5")
    ap.add_argument("--votes", type=int, default=3)
    ap.add_argument("--parallel", type=int, default=4)
    ap.add_argument("--cache", default=os.environ.get("BENCH_CACHE", os.path.expanduser("~/.cache/pipishrimp-bench")))
    a = ap.parse_args()
    tasks = [json.loads(l) for l in open(a.pool) if l.strip()]
    fixes = {t["id"]: gold_patch(t, a.cache) for t in tasks}
    jobs = [(t, i) for t in tasks for i in range(a.votes)]
    votes = collections.defaultdict(list)
    with cf.ThreadPoolExecutor(a.parallel) as ex:
        futs = {ex.submit(judge, a, t, fixes[t["id"]], i): t["id"] for t, i in jobs}
        for f in cf.as_completed(futs):
            tid = futs[f]
            try:
                votes[tid].append(f.result())
            except Exception as e:  # a judge that crashed is a missing vote, not a verdict
                votes[tid].append({"verdict": "error", "reason": str(e)[:200]})
    for t in tasks:
        v = votes[t["id"]]
        counts = collections.Counter(x["verdict"] for x in v)
        t["adequacy"] = dict(counts=dict(counts), reasons=[x.get("reason", "") for x in v],
                             ok=counts["ok"] * 2 > len(v))
        print(json.dumps(t))
        print(f"{t['id']}: {dict(counts)}", file=sys.stderr)


if __name__ == "__main__":
    main()
