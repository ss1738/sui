#!/usr/bin/env python3
"""Checks a C1 schedule against its manifest and against the Poisson model, and proves the checks catch defects.

Usage: c1_validate.py check <schedule dir>      checks one schedule
       c1_validate.py selftest <out.json>        generates schedules, runs the checks, then runs negative controls
"""
import hashlib
import json
import math
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import c1_schedule  # noqa: E402


def check_schedule(rows, man, blob):
    failures = []

    def check(ok, what):
        if not ok:
            failures.append(what)

    check(hashlib.sha256(blob).hexdigest() == man["schedule_sha256"], "schedule bytes match the manifest hash")
    check(len(rows) == man["transactions"], "row count matches the manifest")
    offsets = [r["t_us"] for r in rows]
    check(all(b > a for a, b in zip(offsets, offsets[1:])), "offsets strictly increase")
    check([r["i"] for r in rows] == list(range(len(rows))), "indices are 0..n-1 in order")
    check(len({r["coin"] for r in rows}) == len(rows) and len({r["gas"] for r in rows}) == len(rows), "no owned input is used twice")
    horizon = (man["warmup_s"] + man["measure_s"]) * 1_000_000
    check(all(0 <= o < horizon for o in offsets), "every offset is inside warmup plus measure")
    check(all((r["phase"] == "warmup") == (r["t_us"] < man["warmup_s"] * 1_000_000) for r in rows), "phase labels match the warmup boundary")
    n = len(rows)
    rate = man["offered_rate_tps"]
    t = man["warmup_s"] + man["measure_s"]
    # The count of a Poisson process over t seconds has mean rate*t and standard deviation sqrt(rate*t).
    check(abs(n - rate * t) <= 4 * math.sqrt(rate * t), f"count {n} is within 4 standard deviations of {rate * t:.0f}")
    gaps = [b - a for a, b in zip(offsets, offsets[1:])]
    mean = sum(gaps) / len(gaps)
    sd = math.sqrt(sum((g - mean) ** 2 for g in gaps) / (len(gaps) - 1))
    if n >= 500:
        check(abs(sd / mean - 1) <= 0.12, f"gap coefficient of variation {sd / mean:.3f} is near 1")
        # Kolmogorov-Smirnov distance of the gaps from an exponential with the generating mean (alpha about 0.001).
        scale = 1_000_000 / rate
        ordered = sorted(gaps)
        d = max(max(abs((i + 1) / len(ordered) - (1 - math.exp(-g / scale))), abs(i / len(ordered) - (1 - math.exp(-g / scale)))) for i, g in enumerate(ordered))
        check(d <= 1.95 / math.sqrt(len(ordered)), f"KS distance {d:.4f} from the exponential model")
    return failures


def load(directory: Path):
    blob = (directory / "schedule.jsonl").read_bytes()
    rows = [json.loads(l) for l in blob.decode().split("\n") if l]
    man = json.loads((directory / "manifest.json").read_text())
    return rows, man, blob


def build(seed, rate, warmup, measure, directory: Path):
    rows = c1_schedule.generate(seed, rate, warmup, measure)
    blob = c1_schedule.serialise(rows)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "schedule.jsonl").write_bytes(blob)
    (directory / "manifest.json").write_text(json.dumps(c1_schedule.manifest(seed, rate, warmup, measure, rows, blob), sort_keys=True))
    return rows, json.loads((directory / "manifest.json").read_text()), blob


def reseal(rows, man):
    """Writes the corrupted rows with a manifest hash that matches them, so that only the content checks can catch the defect."""
    blob = c1_schedule.serialise(rows)
    man = dict(man, schedule_sha256=hashlib.sha256(blob).hexdigest(), transactions=len(rows))
    return rows, man, blob


def selftest(out_path):
    result = {"checks": [], "negative_controls": []}
    scratch = Path(tempfile.mkdtemp(prefix="c1-"))
    # Positive controls: the seeds and four of the rates of the planned matrix pass.
    for seed in (101, 102, 103, 104, 105):
        for rate in (10, 20, 100, 400):
            rows, man, blob = build(seed, rate, 30, 120, scratch / f"s{seed}_r{rate}")
            failures = check_schedule(rows, man, blob)
            result["checks"].append({"seed": seed, "rate": rate, "transactions": len(rows), "gap_cv": round(man["gap_cv"], 4), "failures": failures})
    # Reproducibility: the command-line tool gives the same bytes, and a new seed or rate gives different bytes.
    outputs = []
    for run in ("a", "b"):
        subprocess.run([sys.executable, "-I", str(HERE / "c1_schedule.py"), "--seed", "7", "--rate", "50", "--out", str(scratch / f"cli_{run}")], check=True, capture_output=True)
        outputs.append((scratch / f"cli_{run}" / "schedule.jsonl").read_bytes())
    result["reproducible_bytes"] = outputs[0] == outputs[1]
    result["api_matches_cli_for_integer_rate"] = c1_schedule.serialise(c1_schedule.generate(7, 50, 30, 120)) == outputs[0]
    other_seed = c1_schedule.serialise(c1_schedule.generate(8, 50, 30, 120))
    other_rate = c1_schedule.serialise(c1_schedule.generate(7, 51, 30, 120))
    result["seed_changes_bytes"] = other_seed != outputs[0]
    result["rate_changes_bytes"] = other_rate != outputs[0]
    # Negative controls: each corruption must produce a failure that names the defect.
    rows, man, blob = build(3, 100, 30, 120, scratch / "base")

    def control(name, corrupt, expect):
        r, m, b = corrupt([dict(x) for x in rows], dict(man))
        failures = check_schedule(r, m, b)
        hit = any(expect in f for f in failures)
        result["negative_controls"].append({"control": name, "detected": hit, "expected": expect, "failures": failures})

    def duplicate_slot(r, m):
        r[10]["coin"] = r[9]["coin"]
        return reseal(r, m)

    def unsorted(r, m):
        r[20]["t_us"], r[21]["t_us"] = r[21]["t_us"], r[20]["t_us"]
        return reseal(r, m)

    def periodic(r, m):
        step = 1_000_000 // 100
        for k, row in enumerate(r):
            row["t_us"] = (k + 1) * step
            row["phase"] = "warmup" if row["t_us"] < 30_000_000 else "measure"
        return reseal([x for x in r if x["t_us"] < 150_000_000], m)

    def half_rate(r, m):
        return reseal(r[::2] and [dict(x, i=k, coin=k, gas=k) for k, x in enumerate(r[::2])], m)

    def tampered_bytes(r, m):
        b = c1_schedule.serialise(r)
        return r, m, b + b"\n"

    def wrong_phase(r, m):
        r[5]["phase"] = "measure"
        return reseal(r, m)

    def outside_horizon(r, m):
        r[-1]["t_us"] = 151_000_000
        return reseal(r, m)

    control("a coin slot is used by two transactions", duplicate_slot, "no owned input is used twice")
    control("two offsets are out of order", unsorted, "offsets strictly increase")
    control("a periodic schedule replaces the Poisson one", periodic, "gap coefficient of variation")
    control("every second transaction is dropped (half the rate)", half_rate, "standard deviations")
    control("the schedule file is altered after the manifest was written", tampered_bytes, "match the manifest hash")
    control("a warmup transaction is labelled as measure", wrong_phase, "phase labels")
    control("an offset is after the end of the offering window", outside_horizon, "inside warmup plus measure")
    result["all_passed"] = (
        all(not c["failures"] for c in result["checks"])
        and result["reproducible_bytes"]
        and result["api_matches_cli_for_integer_rate"]
        and result["seed_changes_bytes"]
        and result["rate_changes_bytes"]
        and all(c["detected"] for c in result["negative_controls"])
    )
    json.dump(result, open(out_path, "w"), indent=1, sort_keys=True)
    for c in result["negative_controls"]:
        print(("DETECTED " if c["detected"] else "MISSED   ") + c["control"])
    print("positive controls clean:", all(not c["failures"] for c in result["checks"]), "| reproducible:", result["reproducible_bytes"])
    sys.exit(0 if result["all_passed"] else 1)


if __name__ == "__main__":
    if sys.argv[1] == "check":
        rows, man, blob = load(Path(sys.argv[2]))
        failures = check_schedule(rows, man, blob)
        print(json.dumps({"failures": failures}, indent=1))
        sys.exit(1 if failures else 0)
    selftest(sys.argv[2])
