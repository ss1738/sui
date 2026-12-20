#!/usr/bin/env python3
"""Aggregates per-run C1 reports over seeds.

Usage: c1_aggregate.py <baseline arm id> <out.json> <run report.json>...

Per (arm, rate): mean, standard deviation and a two-sided 95% Student t interval over the valid seeds.
Per (other arm, rate): the paired difference to the baseline arm on the same seed, which shares one
schedule, with the same interval. Invalid runs are listed and excluded. With fewer than two valid
values the interval is null. The intervals describe seed to seed variation of this setup; they are not
a test of any claim.
"""
import json
import math
import sys

# Two-sided 95% critical values of Student's t distribution, by degrees of freedom.
T975 = {1: 12.706, 2: 4.303, 3: 3.182, 4: 2.776, 5: 2.571, 6: 2.447, 7: 2.365, 8: 2.306, 9: 2.262, 10: 2.228,
        11: 2.201, 12: 2.179, 13: 2.160, 14: 2.145, 15: 2.131, 16: 2.120, 17: 2.110, 18: 2.101, 19: 2.093, 20: 2.086,
        21: 2.080, 22: 2.074, 23: 2.069, 24: 2.064, 25: 2.060, 26: 2.056, 27: 2.052, 28: 2.048, 29: 2.045, 30: 2.042}

METRICS = {
    "goodput_cohort_tps": lambda r: r["goodput_cohort_tps"],
    "completions_in_window_tps": lambda r: r["completions_in_window_tps"],
    "latency_p50_ms": lambda r: r["latency_from_submit"]["p50_ms"],
    "latency_p95_ms": lambda r: r["latency_from_submit"]["p95_ms"],
    "latency_p99_ms": lambda r: r["latency_from_submit"]["p99_ms"],
    "latency_mean_ms": lambda r: r["latency_from_submit"]["mean_ms"],
    "generator_lag_p99_ms": lambda r: r["generator"].get("lag_p99_ms"),
    "validator_cores_used_mean": lambda r: mean_or_none([v["cores_used"] for v in ((r.get("resources") or {}).get("validators") or {}).values() if v["cores_used"] is not None]),
    "host_cpu_busy_fraction": lambda r: ((r.get("resources") or {}).get("host") or {}).get("cpu_busy_fraction"),
}


def mean_or_none(values):
    return sum(values) / len(values) if values else None


def interval(values):
    values = [v for v in values if v is not None]
    n = len(values)
    if n == 0:
        return {"n": 0, "mean": None, "sd": None, "ci95": None, "values": []}
    m = sum(values) / n
    if n < 2:
        return {"n": n, "mean": m, "sd": None, "ci95": None, "values": values}
    sd = math.sqrt(sum((v - m) ** 2 for v in values) / (n - 1))
    t = T975.get(n - 1, 1.96)
    half = t * sd / math.sqrt(n)
    return {"n": n, "mean": m, "sd": sd, "ci95": [m - half, m + half], "half_width": half, "values": values}


def aggregate(baseline, reports):
    valid = [r for r in reports if r["valid"]]
    excluded = [{"run": r["run"], "arm": r["arm"], "seed": r["seed"], "rate_tps": r["rate_tps"], "reasons": r["invalid_reasons"]} for r in reports if not r["valid"]]
    groups = {}
    for r in valid:
        groups.setdefault((r["arm"], r["rate_tps"]), {})[r["seed"]] = r
    out = {"baseline": baseline, "cells": [], "paired": [], "excluded_runs": excluded, "runs_total": len(reports), "runs_valid": len(valid)}
    for (arm, rate), by_seed in sorted(groups.items()):
        cell = {"arm": arm, "rate_tps": rate, "seeds": sorted(by_seed)}
        for name, get in METRICS.items():
            cell[name] = interval([get(by_seed[s]) for s in sorted(by_seed)])
        out["cells"].append(cell)
    for (arm, rate), by_seed in sorted(groups.items()):
        if arm == baseline:
            continue
        base = groups.get((baseline, rate), {})
        shared = sorted(set(by_seed) & set(base))
        row = {"arm": arm, "versus": baseline, "rate_tps": rate, "paired_seeds": shared}
        for name, get in METRICS.items():
            diffs = []
            for s in shared:
                a, b = get(by_seed[s]), get(base[s])
                diffs.append(None if a is None or b is None else a - b)
            row[name + "_difference"] = interval(diffs)
        out["paired"].append(row)
    return out


def table(agg):
    lines = ["| arm | rate | seeds | goodput tps | p50 ms | p95 ms | p99 ms |", "|---|---|---|---|---|---|---|"]

    def cell(x):
        if x["mean"] is None:
            return "n/a"
        if x["ci95"] is None:
            return f"{x['mean']:.2f} (n={x['n']})"
        return f"{x['mean']:.2f} ±{x['half_width']:.2f}"

    for c in agg["cells"]:
        lines.append(f"| {c['arm']} | {c['rate_tps']:g} | {len(c['seeds'])} | {cell(c['goodput_cohort_tps'])} | {cell(c['latency_p50_ms'])} | {cell(c['latency_p95_ms'])} | {cell(c['latency_p99_ms'])} |")
    return "\n".join(lines)


if __name__ == "__main__":
    baseline, out_path = sys.argv[1], sys.argv[2]
    reports = [json.load(open(p)) for p in sys.argv[3:]]
    agg = aggregate(baseline, reports)
    json.dump(agg, open(out_path, "w"), indent=1, sort_keys=True)
    print(table(agg))
    print(f"{agg['runs_valid']} valid of {agg['runs_total']} runs; excluded: {len(agg['excluded_runs'])}")
