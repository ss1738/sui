#!/usr/bin/env python3
"""Open-loop schedule for the C1 workload: independent owned-object transfers at a fixed offered rate.

Usage: c1_schedule.py --seed S --rate TPS --warmup-s 30 --measure-s 120 --out DIR

Writes DIR/schedule.jsonl (one line per transaction: index, offset in microseconds, phase, coin slot,
gas slot) and DIR/manifest.json (parameters, counts, rates, sha256 of the schedule). Arrivals are a
Poisson process: gaps are exponential with mean 1/rate. Transaction i uses coin slot i and gas slot i,
so no two transactions share an owned input, and no transaction touches a shared object. The same
(seed, rate) gives a byte-identical schedule, which both arms of a pair consume. The schedule seed is
derived from the base seed and the rate so that schedules at different rates are independent.
Nothing here contacts a network.
"""
import argparse
import hashlib
import json
import math
import random
from pathlib import Path

DRAIN_NOTE = "No transaction is offered after warmup + measure seconds; the drain period only observes."


def derived_seed(seed: int, rate: float) -> int:
    digest = hashlib.sha256(f"c1:{seed}:{float(rate)!r}".encode()).digest()
    return int.from_bytes(digest[:8], "big")


def generate(seed: int, rate: float, warmup_s: float, measure_s: float):
    rng = random.Random(derived_seed(seed, rate))
    horizon_us = int(round((warmup_s + measure_s) * 1_000_000))
    warmup_us = int(round(warmup_s * 1_000_000))
    rows = []
    t = 0.0
    last = -1
    while True:
        t += -math.log(1.0 - rng.random()) / rate * 1_000_000
        offset = max(int(t), last + 1)
        if offset >= horizon_us:
            break
        rows.append(
            {"i": len(rows), "t_us": offset, "phase": "warmup" if offset < warmup_us else "measure", "coin": len(rows), "gas": len(rows)}
        )
        last = offset
    return rows


def serialise(rows) -> bytes:
    return "".join(json.dumps(r, separators=(",", ":")) + "\n" for r in rows).encode()


def manifest(seed, rate, warmup_s, measure_s, rows, blob) -> dict:
    gaps = [b["t_us"] - a["t_us"] for a, b in zip(rows, rows[1:])]
    mean_gap = sum(gaps) / len(gaps)
    var = sum((g - mean_gap) ** 2 for g in gaps) / (len(gaps) - 1)
    measure = [r for r in rows if r["phase"] == "measure"]
    return {
        "kind": "c1_owned_transfer_open_loop",
        "seed": seed,
        "derived_seed": derived_seed(seed, rate),
        "offered_rate_tps": rate,
        "warmup_s": warmup_s,
        "measure_s": measure_s,
        "transactions": len(rows),
        "transactions_in_warmup": len(rows) - len(measure),
        "transactions_in_measure": len(measure),
        "achieved_rate_tps": len(rows) / (warmup_s + measure_s),
        "achieved_measure_rate_tps": len(measure) / measure_s,
        "mean_gap_us": mean_gap,
        "gap_cv": math.sqrt(var) / mean_gap,
        "coins_needed_to_transfer": len(rows),
        "gas_coins_needed": len(rows),
        "schedule_sha256": hashlib.sha256(blob).hexdigest(),
        "note": DRAIN_NOTE,
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--seed", type=int, required=True)
    parser.add_argument("--rate", type=float, required=True)
    parser.add_argument("--warmup-s", type=float, default=30)
    parser.add_argument("--measure-s", type=float, default=120)
    parser.add_argument("--out", required=True)
    args = parser.parse_args()
    rows = generate(args.seed, args.rate, args.warmup_s, args.measure_s)
    blob = serialise(rows)
    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    (out / "schedule.jsonl").write_bytes(blob)
    (out / "manifest.json").write_text(json.dumps(manifest(args.seed, args.rate, args.warmup_s, args.measure_s, rows, blob), indent=1, sort_keys=True) + "\n")
    print(f"{len(rows)} transactions, sha256 {hashlib.sha256(blob).hexdigest()}")


if __name__ == "__main__":
    main()
