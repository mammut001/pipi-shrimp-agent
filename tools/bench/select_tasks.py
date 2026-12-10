#!/usr/bin/env python3
"""Pick the benchmark from judged and calibrated tasks.

Keeps the tasks that passed the adequacy gate, records each one's calibration pass rate (the reference agent,
4 runs) and gives each a fixed split by hash of its id: "dev" (iterate on it) or "holdout" (only to confirm a
change at the end, so the benchmark is not tuned to). Compare settings on NEW runs, never on these.

Every pass rate is useful: the reference agent is very consistent (on 2026-12-10, 13 of 16 hard tasks passed
4/4 and 2 failed 4/4), and a change shows as tasks that flip - always-failing ones that start passing
(an improvement), always-passing ones that start failing (a regression, and they carry the cost signal).
--lo/--hi narrow it to a band when wanted.

    select_tasks.py judged.jsonl calib-dir [calib-dir ...] > tasks.jsonl
"""
import argparse, collections, hashlib, json, os, sys


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("judged")
    ap.add_argument("calib", nargs="+")
    ap.add_argument("--lo", type=float, default=0.0)
    ap.add_argument("--hi", type=float, default=1.0)
    ap.add_argument("--holdout", type=float, default=0.3, help="share of tasks in the holdout split")
    ap.add_argument("--per-repo", type=int, default=8, help="most tasks from one repository")
    a = ap.parse_args()
    runs = collections.defaultdict(list)
    for d in a.calib:
        for l in open(os.path.join(d, "results.jsonl")):
            r = json.loads(l)
            runs[r["task"]].append(bool(r["accepted"]))
    kept, per_repo, why = [], collections.Counter(), collections.Counter()
    for l in open(a.judged):
        t = json.loads(l)
        if not t.get("adequacy", {}).get("ok"):
            why["inadequate issue"] += 1
            continue
        r = runs.get(t["id"])
        if not r:
            why["not calibrated"] += 1
            continue
        rate = sum(r) / len(r)
        t["calibration"] = dict(runs=len(r), passed=sum(r), rate=round(rate, 3))
        if not a.lo <= rate <= a.hi:
            why["always passed" if rate > a.hi else "always failed"] += 1
            continue
        if per_repo[t["name"]] >= a.per_repo:
            why["repository cap"] += 1
            continue
        per_repo[t["name"]] += 1
        h = int(hashlib.sha256(t["id"].encode()).hexdigest(), 16) % 1000
        t["split"] = "holdout" if h < a.holdout * 1000 else "dev"
        kept.append(t)
    for t in kept:
        print(json.dumps(t))
    splits = collections.Counter(t["split"] for t in kept)
    print(f"kept {len(kept)} ({dict(splits)}) from {len(per_repo)} repositories; dropped: {dict(why)}", file=sys.stderr)


if __name__ == "__main__":
    main()
