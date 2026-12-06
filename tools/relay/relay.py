#!/usr/bin/env python3
"""Relay a coding task through external agent CLIs: one works, we verify, the next continues.

    relay.py --task real.jsonl:more-itertools-cca3294 --python venv/bin/python --cache clones \
             --chain claude,agy --handoff packet --out /tmp/relay-1

Rules this prototype tests:
  * every stage works in the same git work tree; after it we commit a checkpoint, so the diff of each
    stage is its own;
  * the ACCEPTANCE COMMAND is run by this script, never trusted from the agent's report;
  * the next agent gets a handoff packet made from facts (files changed, the real test output) and the
    previous agent's last message only as an unverified claim; `--handoff cold` gives it just the task;
  * the relay stops at the first stage whose acceptance passes, or when the chain is used up.
Each agent is started the way its own `--help` documents for non-interactive use, in a temporary
directory, and uses the user's own login; nothing here reads or copies credentials.
"""
import argparse, json, os, shutil, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "bench"))
import bench  # noqa: E402  (real_task builds the task tree and the acceptance command)

# name -> argv for one non-interactive turn that may edit files and run commands in the work dir.
ADAPTERS = {
    "claude": lambda p: ["claude", "-p", p, "--permission-mode", "auto", "--output-format", "json"],
    "cursor-agent": lambda p: ["cursor-agent", "-p", p, "--output-format", "json", "--force", "--sandbox", "enabled"],
    "agy": lambda p: ["agy", "-p", p, "--mode", "auto", "--output-format", "json"],
}


def clean_env():
    """The environment for an external agent: without the host session's credentials and routing.
    Started from inside another agent's session, `claude` inherited its ANTHROPIC_AUTH_TOKEN and
    answered 401; the vendor CLI must use its own saved login."""
    drop = ("ANTHROPIC_", "CLAUDE", "AI_AGENT", "OPENAI_", "CURSOR_")
    return {k: v for k, v in os.environ.items() if not k.startswith(drop)}


def sh(cmd, cwd, timeout=600, shell=False):
    r = subprocess.run(cmd, cwd=cwd, shell=shell, capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL, env=clean_env())
    return r.returncode, (r.stdout + r.stderr)


def git(cwd, *a):
    return sh(["git", "-c", "user.name=relay", "-c", "user.email=relay@localhost", *a], cwd)[1]


def final_message(raw):
    """The agent's last words from its json output; the raw text when it is not json we know."""
    try:
        j = json.loads(raw)
        return str(j.get("result") or j.get("response") or j.get("text") or raw), j.get("total_cost_usd")
    except ValueError:
        return raw, None


def packet(task, prev_name, stage, base, work, accept_out, claim, mode):
    if mode == "cold":
        return task + f"\n\nThe acceptance command must exit 0. Do not change the tests."
    stat = git(work, "diff", "--stat", base, "HEAD").strip() or "(no file was changed)"
    return (f"{task}\n\n---\nThis is stage {stage} of a relay. The previous agent ({prev_name}) worked on it first and stopped.\n"
            f"Files it changed (checked from git, not reported by the agent):\n{stat}\n\n"
            f"Result of running the acceptance command on that work (run by the relay, still failing):\n{accept_out[-2500:]}\n\n"
            f"What the previous agent said (its own claim, NOT verified; check before relying on it):\n{claim[-1200:]}\n\n"
            f"Continue from the current state of the files. Do not redo work that is already right. Do not change the tests. "
            f"Finish when the acceptance command exits 0.")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--task", required=True, help="FILE.jsonl:task-id from bench/mine.py")
    ap.add_argument("--python", required=True)
    ap.add_argument("--cache", required=True, help="where mine.py cloned the repositories")
    ap.add_argument("--chain", required=True, help="comma list of agents, in order: " + ",".join(ADAPTERS))
    ap.add_argument("--handoff", choices=["packet", "cold"], default="packet")
    ap.add_argument("--first-suffix", default="", help="extra text for stage 1 only (e.g. to make it stop early)")
    ap.add_argument("--timeout", type=int, default=900)
    ap.add_argument("--first-timeout", type=int, default=0, help="seconds for stage 1 only; the agent is killed then, leaving a half-finished work tree to hand over")
    ap.add_argument("--out", required=True)
    a = ap.parse_args()

    path, tid = a.task.rsplit(":", 1)
    spec = next(json.loads(l) for l in open(path) if json.loads(l)["id"] == tid)
    work = os.path.join(os.path.abspath(a.out), "work")
    shutil.rmtree(a.out, ignore_errors=True)
    os.makedirs(work)
    task, accept = bench.real_task(spec, work, a.python, os.path.abspath(a.cache))
    git(work, "init", "-q")
    git(work, "add", "-A")
    git(work, "commit", "-q", "-m", "base")
    base = git(work, "rev-parse", "HEAD").strip()

    log, prev, accept_out, claim = [], None, "", ""
    for i, name in enumerate(a.chain.split(","), 1):
        prompt = task + (("\n\n" + a.first_suffix) if i == 1 and a.first_suffix else "") if i == 1 else packet(task, prev, i, base, work, accept_out, claim, a.handoff)
        t0 = time.time()
        try:
            rc, raw = sh(ADAPTERS[name](prompt), work, a.first_timeout if i == 1 and a.first_timeout else a.timeout)
        except subprocess.TimeoutExpired:
            rc, raw = 124, ""
        claim, cost = final_message(raw)
        if rc == 124:
            claim = "(the previous agent was stopped by the relay's time limit before it finished; it gave no report)"
        git(work, "add", "-A")
        git(work, "commit", "-q", "--allow-empty", "-m", f"stage {i}: {name}")
        arc, accept_out = sh(accept[0], work, 300, shell=True)
        files = git(work, "diff", "--name-only", f"HEAD~1", "HEAD").split()
        row = dict(stage=i, agent=name, exit=rc, secs=round(time.time() - t0, 1), cost_usd=cost, accepted=arc == 0, files=files)
        log.append(row)
        open(os.path.join(a.out, f"stage{i}-{name}.txt"), "w").write(f"PROMPT:\n{prompt}\n\nOUTPUT:\n{raw}\n\nACCEPT ({arc}):\n{accept_out}")
        print(json.dumps(row), flush=True)
        if arc == 0:
            break
        prev = name
    json.dump(dict(task=tid, handoff=a.handoff, stages=log, accepted=bool(log and log[-1]["accepted"])), open(os.path.join(a.out, "relay.json"), "w"), indent=1)


if __name__ == "__main__":
    main()
