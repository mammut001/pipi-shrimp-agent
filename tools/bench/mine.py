#!/usr/bin/env python3
"""Mine benchmark tasks from the real bug-fix history of small Python libraries.

A task is a commit that fixed a bug and added or changed a test: at the PARENT commit the new test
fails, at the fix commit it passes. The agent gets the parent tree (no git history, so the fix cannot
be looked up), the failing test, and the commit message as the issue text, and must make the test
pass without touching the tests.

    mine.py --python <python with pytest> --repo https://github.com/pytoolz/toolz --src toolz \
            --tests toolz/tests --limit 4 >> tasks/real.json.lines

Each candidate is verified by running it: the test must fail on the parent (with the test patch
applied) and pass with the fix applied, otherwise it is dropped. Output: one JSON object per line.
"""
import argparse, json, os, re, shutil, subprocess, sys, tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import guard  # noqa: E402

CACHE = os.environ.get("BENCH_CACHE", os.path.expanduser("~/.cache/pipishrimp-bench"))
FIXWORDS = re.compile(r"\b(fix|fixes|fixed|bug|crash|wrong|incorrect|regression|raises?|error|broken)\b", re.I)


def sh(cmd, cwd=None, check=True, timeout=300, env=None):
    p = subprocess.run(cmd, cwd=cwd, shell=isinstance(cmd, str), capture_output=True, text=True, timeout=timeout, env=env)
    if check and p.returncode != 0:
        raise RuntimeError(f"{cmd} failed: {p.stderr[-400:]}")
    return p


def clone(repo):
    name = repo.rstrip("/").split("/")[-1].removesuffix(".git")
    dest = os.path.join(CACHE, name)
    os.makedirs(CACHE, exist_ok=True)
    if not os.path.isdir(dest):
        sh(["git", "clone", "-q", "--filter=blob:none", repo, dest], timeout=900)
    return name, dest


def export_tree(repo_dir, rev, dest):
    os.makedirs(dest, exist_ok=True)
    arch = subprocess.Popen(["git", "archive", rev], cwd=repo_dir, stdout=subprocess.PIPE)
    subprocess.run(["tar", "-x", "-C", dest], stdin=arch.stdout, check=True)
    arch.wait()


def run_tests(python, tree, test_files, timeout=180, pythonpath="."):
    env = dict(os.environ, PYTHONPATH=os.path.join(tree, pythonpath), PYTHONDONTWRITEBYTECODE="1")
    rc, out, _ = guard.run([python, "-m", "pytest", "-q", "-x", "-p", "no:cacheprovider", *test_files], timeout, cwd=tree,
                           env=env, stdin=subprocess.DEVNULL)
    if rc == 124:  # a candidate whose tests hang is not a task
        raise RuntimeError(f"tests timed out after {timeout} s")
    return rc, out[-1500:]


def candidates(repo_dir, src, tests, limit_scan, max_files=1, min_lines=0, max_lines=40):
    log = sh(["git", "log", "--no-merges", f"-n{limit_scan}", "--format=%H"], cwd=repo_dir).stdout.split()
    for c in log:
        parent = sh(["git", "rev-parse", f"{c}^"], cwd=repo_dir, check=False).stdout.strip()
        if not parent:
            continue
        msg = sh(["git", "log", "-1", "--format=%s%n%n%b", c], cwd=repo_dir).stdout.strip()
        if not FIXWORDS.search(msg.splitlines()[0]):
            continue
        files = sh(["git", "diff", "--name-only", parent, c], cwd=repo_dir).stdout.split()
        t = [f for f in files if f.startswith(tests) and f.endswith(".py")]
        s = [f for f in files if f.startswith(src + "/") and not f.startswith(tests) and f.endswith(".py")]
        if not 1 <= len(s) <= max_files or not 1 <= len(t) <= 2 or len(files) > len(s) + len(t) + 2:
            continue
        stat = sh(["git", "diff", "--numstat", parent, c, "--", *s], cwd=repo_dir).stdout.split()
        nums = [int(x) for i, x in enumerate(stat) if i % 3 < 2 and x.isdigit()]
        changed = sum(nums)
        if not stat or not min_lines <= changed <= max_lines:
            continue
        yield dict(commit=c, parent=parent, message=msg, test_files=t, src_files=s, src_file=s[0], changed=changed)


def verify(python, repo_dir, cand, pythonpath="."):
    """The new test must fail on the parent and pass with the fix."""
    with tempfile.TemporaryDirectory() as tmp:
        tree = os.path.join(tmp, "t")
        export_tree(repo_dir, cand["parent"], tree)
        patch = sh(["git", "diff", cand["parent"], cand["commit"], "--", *cand["test_files"]], cwd=repo_dir).stdout
        open(os.path.join(tmp, "test.patch"), "w").write(patch)
        sh(["git", "apply", "--whitespace=nowarn", os.path.join(tmp, "test.patch")], cwd=tree)
        rc_before, out_before = run_tests(python, tree, cand["test_files"], pythonpath=pythonpath)
        if rc_before == 0:
            return None, "the test passes before the fix"
        if "ModuleNotFoundError" in out_before or "ImportError" in out_before:
            return None, "the environment cannot import the test's dependencies"
        fix = sh(["git", "diff", cand["parent"], cand["commit"], "--", *cand["src_files"]], cwd=repo_dir).stdout
        open(os.path.join(tmp, "fix.patch"), "w").write(fix)
        sh(["git", "apply", "--whitespace=nowarn", os.path.join(tmp, "fix.patch")], cwd=tree)
        rc_after, out_after = run_tests(python, tree, cand["test_files"], pythonpath=pythonpath)
        if rc_after != 0:
            return None, "the test still fails with the fix applied"
        return patch, out_before


def issue_text(message):
    lines = [l for l in message.splitlines()]
    text = "\n".join(lines).strip()
    text = re.sub(r"\(#\d+\)", "", text)               # PR numbers
    text = re.sub(r"https?://\S+", "", text)           # links to the fix
    return re.sub(r"\n{3,}", "\n\n", text)[:700].strip()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--python", required=True, help="python with pytest installed")
    ap.add_argument("--repo", required=True)
    ap.add_argument("--src", required=True, help="package directory, e.g. toolz")
    ap.add_argument("--tests", required=True, help="tests directory prefix, e.g. toolz/tests")
    ap.add_argument("--limit", type=int, default=4)
    ap.add_argument("--scan", type=int, default=500)
    # Harder tasks: fixes spread over several files and more lines (defaults: one file, at most 40 lines).
    ap.add_argument("--max-files", type=int, default=1, help="most source files the fix may touch")
    ap.add_argument("--min-lines", type=int, default=0, help="fewest changed source lines")
    ap.add_argument("--max-lines", type=int, default=40, help="most changed source lines")
    ap.add_argument("--pythonpath", default=".", help="import root inside the repo (src for a src layout)")
    a = ap.parse_args()
    # The repositories' own test suites run here: never without a memory limit.
    guard.start(3.0, 10.0)
    name, repo_dir = clone(a.repo)
    found = 0
    for cand in candidates(repo_dir, a.src, a.tests, a.scan, a.max_files, a.min_lines, a.max_lines):
        if found >= a.limit:
            break
        try:
            patch, why = verify(a.python, repo_dir, cand, a.pythonpath)
        except Exception as e:  # a candidate that cannot be applied or run is simply not a task
            print(f"skip {cand['commit'][:8]}: {e}", file=sys.stderr)
            continue
        if patch is None:
            print(f"skip {cand['commit'][:8]}: {why}", file=sys.stderr)
            continue
        found += 1
        print(json.dumps(dict(id=f"{name}-{cand['commit'][:7]}", repo=a.repo, name=name, parent=cand["parent"],
                              commit=cand["commit"], test_files=cand["test_files"], test_patch=patch,
                              src_file=cand["src_file"], src_files=cand["src_files"], tests_dir=a.tests,
                              pythonpath=a.pythonpath,
                              changed_lines=cand["changed"],
                              issue=issue_text(cand["message"]))))
        sys.stdout.flush()
        print(f"task {name}-{cand['commit'][:7]}: {cand['message'].splitlines()[0]}", file=sys.stderr)


if __name__ == "__main__":
    main()
