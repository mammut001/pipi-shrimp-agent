#!/usr/bin/env python3
"""Mine benchmark tasks from the real bug-fix history of Python libraries.

A task is a commit that fixed a bug and added or changed a test: at the PARENT commit the new test
fails, at the fix commit it passes. The agent gets the parent tree (no git history, so the fix cannot
be looked up) and a problem statement, and must fix the source; the commit's test changes are hidden
and run afterwards (bench.py --hidden-tests).

    mine.py --python <python with pytest> --repo https://github.com/pytoolz/toolz --src toolz \
            --tests toolz/tests --limit 4 >> tasks/real.jsonl
    mine.py ... --issues --max-files 3 --max-lines 120 --skip-ids tasks/real.jsonl   # issue text, harder fixes

Problem statement: with --issues, the GitHub issue the fix closes (title and body, fetched with `gh api`;
its pull request is found from the commit), as in SWE-bench; a commit without such an issue, or with a
very short one, is not a task. Without --issues, the commit message (which often names the faulty function,
so those tasks are easier).

Mechanical gates, all run here: with the test changes applied, the parent must FAIL every time and the
fix must PASS every time (--repeat runs each, so flaky tests are dropped); a failure that is an import or
collection error on the parent is not the bug, so the candidate is dropped; the test files must finish
within --max-test-secs. Output: one JSON object per line.
"""
import argparse, json, os, re, subprocess, sys, tempfile, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import guard  # noqa: E402

CACHE = os.environ.get("BENCH_CACHE", os.path.expanduser("~/.cache/pipishrimp-bench"))
FIXWORDS = re.compile(r"\b(fix|fixes|fixed|bug|crash|wrong|incorrect|regression|raises?|error|broken)\b", re.I)
CLOSES = re.compile(r"\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\b\s*:?\s*(?:[\w.-]+/[\w.-]+)?#(\d+)", re.I)
SETUP_ERRORS = ("ModuleNotFoundError", "ImportError", "SyntaxError", "errors during collection", "fixture '")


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


def candidates(repo_dir, src, tests, limit_scan, max_files=1, min_lines=0, max_lines=40, need_fixword=True):
    log = sh(["git", "log", "--no-merges", f"-n{limit_scan}", "--format=%H"], cwd=repo_dir).stdout.split()
    for c in log:
        parent = sh(["git", "rev-parse", f"{c}^"], cwd=repo_dir, check=False).stdout.strip()
        if not parent:
            continue
        msg = sh(["git", "log", "-1", "--format=%s%n%n%b", c], cwd=repo_dir).stdout.strip()
        if need_fixword and not FIXWORDS.search(msg.splitlines()[0]):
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


def gh_json(path):
    p = sh(["gh", "api", path], check=False, timeout=60)
    if p.returncode != 0:
        if "rate limit" in (p.stderr + p.stdout).lower():  # wait for the hourly window instead of losing candidates
            time.sleep(120)
            p = sh(["gh", "api", path], check=False, timeout=60)
        if p.returncode != 0:
            return None
    try:
        return json.loads(p.stdout)
    except ValueError:
        return None


def clean_issue(text):
    text = re.sub(r"<!--.*?-->", "", text or "", flags=re.S)       # issue-template comments
    text = re.sub(r"\r\n?", "\n", text)
    return re.sub(r"\n{3,}", "\n\n", text).strip()


def find_issue(slug, commit, message, min_body):
    """The issue the fix closes: from the commit message, else from its pull request's title and body."""
    refs = [int(n) for n in CLOSES.findall(message)]
    prs = gh_json(f"repos/{slug}/commits/{commit}/pulls") or []
    for pr in prs[:2]:
        refs += [int(n) for n in CLOSES.findall(f"{pr.get('title') or ''}\n{pr.get('body') or ''}")]
    pr_numbers = {pr.get("number") for pr in prs}
    for n in dict.fromkeys(refs):
        if n in pr_numbers:
            continue
        issue = gh_json(f"repos/{slug}/issues/{n}")
        if not issue or "pull_request" in issue:  # a pull request is not a problem statement
            continue
        body = clean_issue(issue.get("body"))
        if len(body) < min_body:
            continue
        text = f"{issue.get('title', '').strip()}\n\n{body}"
        labels = [l.get("name", "") for l in issue.get("labels") or []]
        return dict(number=n, url=issue.get("html_url"), text=text[:6000], labels=labels)
    return None


def verify(python, repo_dir, cand, pythonpath=".", repeat=1, max_secs=180):
    """With the test changes applied, the parent must fail and the fix pass, `repeat` times each."""
    with tempfile.TemporaryDirectory() as tmp:
        tree = os.path.join(tmp, "t")
        export_tree(repo_dir, cand["parent"], tree)
        patch = sh(["git", "diff", cand["parent"], cand["commit"], "--", *cand["test_files"]], cwd=repo_dir).stdout
        open(os.path.join(tmp, "test.patch"), "w").write(patch)
        sh(["git", "apply", "--whitespace=nowarn", os.path.join(tmp, "test.patch")], cwd=tree)
        out_before = ""
        for _ in range(repeat):
            rc_before, out_before = run_tests(python, tree, cand["test_files"], pythonpath=pythonpath)
            if rc_before == 0:
                return None, "the test passes before the fix"
            if any(e in out_before for e in SETUP_ERRORS):
                return None, "the parent fails on setup (import/collection), not on the bug"
        fix = sh(["git", "diff", cand["parent"], cand["commit"], "--", *cand["src_files"]], cwd=repo_dir).stdout
        open(os.path.join(tmp, "fix.patch"), "w").write(fix)
        sh(["git", "apply", "--whitespace=nowarn", os.path.join(tmp, "fix.patch")], cwd=tree)
        for _ in range(repeat):
            t0 = time.time()
            rc_after, out_after = run_tests(python, tree, cand["test_files"], pythonpath=pythonpath, timeout=max_secs)
            if rc_after != 0:
                return None, "the test fails with the fix applied (or is flaky)"
            if time.time() - t0 > max_secs:
                return None, "the tests are too slow"
        return patch, out_before


def issue_text(message):
    text = message.strip()
    text = re.sub(r"\(#\d+\)", "", text)               # PR numbers
    text = re.sub(r"https?://\S+", "", text)           # links to the fix
    return re.sub(r"\n{3,}", "\n\n", text)[:700].strip()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--python", required=True, help="python with pytest installed")
    ap.add_argument("--repo", required=True)
    ap.add_argument("--src", required=True, help="package directory (prefix), e.g. toolz or src")
    ap.add_argument("--tests", required=True, help="tests directory prefix, e.g. toolz/tests")
    ap.add_argument("--limit", type=int, default=4)
    ap.add_argument("--scan", type=int, default=500)
    # Harder tasks: fixes spread over several files and more lines (defaults: one file, at most 40 lines).
    ap.add_argument("--max-files", type=int, default=1, help="most source files the fix may touch")
    ap.add_argument("--min-lines", type=int, default=0, help="fewest changed source lines")
    ap.add_argument("--max-lines", type=int, default=40, help="most changed source lines")
    ap.add_argument("--pythonpath", default=".", help="import root inside the repo (src for a src layout)")
    ap.add_argument("--issues", action="store_true", help="problem statement = the GitHub issue the fix closes (needs gh)")
    ap.add_argument("--min-issue-body", type=int, default=150, help="shortest issue body accepted (characters)")
    ap.add_argument("--repeat", type=int, default=3, help="runs of the parent and of the fix (flaky tests are dropped)")
    ap.add_argument("--max-test-secs", type=int, default=90, help="slowest accepted run of the test files")
    ap.add_argument("--skip-ids", help="JSON-lines file of tasks already mined (their ids are skipped)")
    a = ap.parse_args()
    # The repositories' own test suites run here: never without a memory limit.
    guard.start()
    name, repo_dir = clone(a.repo)
    slug = "/".join(a.repo.rstrip("/").removesuffix(".git").split("/")[-2:])
    seen = set()
    if a.skip_ids and os.path.exists(a.skip_ids):
        seen = {json.loads(l)["id"] for l in open(a.skip_ids) if l.strip()}
    found = 0
    for cand in candidates(repo_dir, a.src, a.tests, a.scan, a.max_files, a.min_lines, a.max_lines, need_fixword=not a.issues):
        if found >= a.limit:
            break
        tid = f"{name}-{cand['commit'][:7]}"
        if tid in seen:
            continue
        issue = None
        if a.issues:
            issue = find_issue(slug, cand["commit"], cand["message"], a.min_issue_body)
            if not issue:
                continue  # no problem statement: not a task (most commits; not worth a line on stderr)
        try:
            patch, why = verify(a.python, repo_dir, cand, a.pythonpath, a.repeat, a.max_test_secs)
        except Exception as e:  # a candidate that cannot be applied or run is simply not a task
            print(f"skip {cand['commit'][:8]}: {e}", file=sys.stderr)
            continue
        if patch is None:
            print(f"skip {cand['commit'][:8]}: {why}", file=sys.stderr)
            continue
        found += 1
        task = dict(id=tid, repo=a.repo, name=name, parent=cand["parent"],
                    commit=cand["commit"], test_files=cand["test_files"], test_patch=patch,
                    src_file=cand["src_file"], src_files=cand["src_files"], tests_dir=a.tests,
                    pythonpath=a.pythonpath, changed_lines=cand["changed"],
                    issue=issue["text"] if issue else issue_text(cand["message"]),
                    issue_source="github-issue" if issue else "commit-message")
        if issue:
            task["issue_url"] = issue["url"]
            task["issue_labels"] = issue["labels"]
        print(json.dumps(task))
        sys.stdout.flush()
        print(f"task {tid}: {cand['message'].splitlines()[0]}", file=sys.stderr)


if __name__ == "__main__":
    main()
