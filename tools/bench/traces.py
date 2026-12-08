#!/usr/bin/env python3
"""Where the requests of bench runs went: tool errors by kind, and requests after the last passing test.

    traces.py /tmp/bench-1 [/tmp/bench-2 ...]

Reads each run's own database (`<out>/runs/*/data/data.db`, left by bench.py). A request after the last
passing test run (with no edit after it) is either the final answer (1 is normal) or extra checking.
"""
import collections, glob, json, re, sqlite3, sys

TEST = re.compile(r"pytest|cargo test|npm (run )?test|go test|jest|vitest")
PASSED = re.compile(r"\d+ passed|test result: ok|Tests?:\s+\d+ passed")
FAILED = re.compile(r"\d+ failed|FAILED|test result: FAILED|\berror\b", re.I)


def args_of(call):
    a = call.get("arguments")
    try:
        return json.loads(a) if isinstance(a, str) else (a or {})
    except ValueError:
        return {}


def main(dirs):
    errors, tails, examples = collections.Counter(), collections.Counter(), {}
    runs = requests = 0
    for d in dirs:
        for db in sorted(glob.glob(f"{d}/runs/*/data/data.db")):
            rows = sqlite3.connect(db).execute(
                "select role, content, tool_calls from messages order by created_at, rowid").fetchall()
            if not rows:
                continue
            runs += 1
            answers = [i for i, r in enumerate(rows) if r[0] == "assistant"]
            requests += len(answers)
            pending, green = None, None
            for i, (role, content, calls) in enumerate(rows):
                if role == "assistant" and calls:
                    for c in json.loads(calls):
                        if c["name"] in ("edit_file", "write_file"):
                            green = None
                        if c["name"] == "execute_command" and TEST.search(str(args_of(c).get("command", ""))):
                            pending = (i, c["id"])
                if role == "user" and content.startswith("__TOOL_RESULT__"):
                    body = content.split(":", 2)[2] if content.count(":") >= 2 else ""
                    m = re.match(r"Schema validation failed for tool '(\w+)'|Error: ([^\n]{0,50})", body)
                    if m:
                        kind = f"schema: {m.group(1)}" if m.group(1) else "error: " + re.sub(r"/\S+", "<path>", m.group(2))
                        errors[kind] += 1
                        examples.setdefault(kind, body[:240].replace("\n", " | "))
                    if pending and pending[1] in content:
                        ok = PASSED.search(body) and not FAILED.search(body)
                        green = pending[0] if ok else None
                        pending = None
            if green is not None:
                tails[sum(1 for j in answers if j > green)] += 1
    print(f"runs {runs}, requests {requests} ({requests / max(runs, 1):.1f}/run)")
    print("requests after the last passing test:", dict(sorted(tails.items())))
    print(f"tool errors: {sum(errors.values())}")
    for kind, n in errors.most_common(20):
        print(f"  {n:4}  {kind}\n        {examples[kind]}")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    main(sys.argv[1:])
