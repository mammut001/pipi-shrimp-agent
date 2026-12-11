#!/usr/bin/env python3
"""Paired comparison of two variants in one bench.py results file.

    compare.py <out-dir> <base-variant> <other-variant> [--tasks tasks.jsonl]

With --tasks, runs of tasks marked "excluded" there are left out (tasks found unfair after the runs).

Per task the mean of its runs, then a bootstrap over tasks (10000 resamples, fixed seed) of the mean
difference other - base, for pass rate, cost, requests and seconds."""
import json, random, statistics as st, sys

d, base, other = sys.argv[1:4]
rows = [json.loads(l) for l in open(f"{d}/results.jsonl")]
cut = [r for r in rows if r.get("infra")]
if cut:
    print(f"left out {len(cut)} runs cut short by the provider")
rows = [r for r in rows if not r.get("infra")]
if "--tasks" in sys.argv:
    spec = sys.argv[sys.argv.index("--tasks") + 1]
    excluded = {j["id"] for j in map(json.loads, open(spec)) if j.get("excluded")}
    rows = [r for r in rows if r["task"] not in excluded]
    print(f"left out {len(excluded)} excluded tasks")


def per_task(variant, key):
    out = {}
    for r in rows:
        if r["variant"] != variant or r[key] is None:
            continue
        v = 1.0 if (key == "accepted" and r[key]) else (0.0 if key == "accepted" else float(r[key]))
        out.setdefault(r["task"], []).append(v)
    return {t: st.mean(v) for t, v in out.items()}


for v in (base, other):
    rs = [r for r in rows if r["variant"] == v]
    n = len(rs)
    if not n:
        sys.exit(f"no runs for {v}")
    costs = [r["cost"] for r in rs if r["cost"] is not None]
    print(f"{v}: {n} runs, pass {sum(r['accepted'] for r in rs)}/{n} ({100 * sum(r['accepted'] for r in rs) / n:.1f}%), "
          f"$/run {st.mean(costs):.4f}, req/run {st.mean(r['requests'] for r in rs):.1f}, median {st.median(r['secs'] for r in rs):.0f}s")
print(f"\n{other} minus {base} (paired over tasks; mean difference, 95% bootstrap CI):")
for key, label in (("accepted", "pass rate"), ("cost", "cost per run ($)"), ("requests", "requests per run"), ("secs", "seconds per run")):
    a, b = per_task(base, key), per_task(other, key)
    tasks = sorted(set(a) & set(b))
    if len(tasks) < 5:
        continue
    diffs = [b[t] - a[t] for t in tasks]
    rnd = random.Random(7)
    means = sorted(st.mean(rnd.choices(diffs, k=len(diffs))) for _ in range(10000))
    print(f"  - {label}: {st.mean(diffs):+.4f}  [{means[250]:+.4f}, {means[9750]:+.4f}]  ({len(tasks)} tasks)")
