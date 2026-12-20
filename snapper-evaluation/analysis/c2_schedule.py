#!/usr/bin/env python3
"""Open-loop schedule for the C2 workload: shared-object contention next to independent owned transfers.

Usage: c2_schedule.py --seed S --rate TPS --shared-fraction F --shared-objects K --skew THETA
                      --warmup-s 30 --measure-s 120 --out DIR

Arrivals are a Poisson process as in C1. Each transaction is of class "shared" with probability F, and
touches one of K shared objects chosen with Zipf weights 1 / (rank + 1) ** THETA (THETA 0 is uniform), or of
class "owned", which is an independent owned transfer. With a mixed fraction M above 0, a shared
transaction is of class "mixed" with probability M: one transaction with a shared input and an owned coin
of its own. A schedule with M 0 is byte-identical to one written before the option existed. Every transaction has its own gas slot. An owned
transaction also has its own coin slot, so no two owned transactions share an owned input. A shared
transaction has no coin slot. The same arguments give a byte-identical schedule. The seed is derived
from every parameter, so that schedules that differ in one parameter are independent.

The manifest reports the class counts, the share of each shared object, and the share of shared
transactions whose previous transaction on the same object was less than CONTENTION_WINDOW_MS earlier,
which is the quantity that makes the workload contended. split_by_class groups client records by class
for per-class latency reports. Nothing here contacts a network.
"""
import argparse
import bisect
import hashlib
import json
import math
import random
from pathlib import Path

CONTENTION_WINDOW_MS = 100
CLASSES = ("owned", "shared", "mixed")
TOUCHING_SHARED = ("shared", "mixed")


def derived_seed(seed, rate, shared_fraction, shared_objects, skew, mixed_fraction=0.0):
    key = f"c2:{seed}:{float(rate)!r}:{float(shared_fraction)!r}:{shared_objects}:{float(skew)!r}"
    if mixed_fraction:
        key += f":mixed:{float(mixed_fraction)!r}"
    return int.from_bytes(hashlib.sha256(key.encode()).digest()[:8], "big")


def zipf_cumulative(shared_objects, skew):
    weights = [1.0 / (rank + 1) ** skew for rank in range(shared_objects)]
    total = sum(weights)
    cumulative, running = [], 0.0
    for weight in weights:
        running += weight / total
        cumulative.append(running)
    cumulative[-1] = 1.0
    return cumulative


def generate(seed, rate, shared_fraction, shared_objects, skew, warmup_s, measure_s, mixed_fraction=0.0):
    if not 0.0 <= shared_fraction <= 1.0:
        raise ValueError("shared fraction must be between 0 and 1")
    if shared_objects < 1:
        raise ValueError("at least one shared object is needed")
    if skew < 0:
        raise ValueError("skew must not be negative")
    if not 0.0 <= mixed_fraction <= 1.0:
        raise ValueError("mixed fraction must be between 0 and 1")
    rng = random.Random(derived_seed(seed, rate, shared_fraction, shared_objects, skew, mixed_fraction))
    cumulative = zipf_cumulative(shared_objects, skew)
    horizon_us = int(round((warmup_s + measure_s) * 1_000_000))
    warmup_us = int(round(warmup_s * 1_000_000))
    rows, t, last, coins = [], 0.0, -1, 0
    while True:
        t += -math.log(1.0 - rng.random()) / rate * 1_000_000
        offset = max(int(t), last + 1)
        if offset >= horizon_us:
            break
        shared = rng.random() < shared_fraction
        row = {"i": len(rows), "t_us": offset, "phase": "warmup" if offset < warmup_us else "measure",
               "class": "shared" if shared else "owned", "gas": len(rows)}
        if shared:
            row["object"] = bisect.bisect_left(cumulative, rng.random())
            row["coin"] = None
            # A mixed transaction also moves its own coin. The draw is made only when mixed
            # transactions are asked for, so a schedule without them is byte-identical to before.
            if mixed_fraction and rng.random() < mixed_fraction:
                row["class"] = "mixed"
                row["coin"] = coins
                coins += 1
        else:
            row["object"] = None
            row["coin"] = coins
            coins += 1
        rows.append(row)
        last = offset
    return rows


def serialise(rows):
    return "".join(json.dumps(r, separators=(",", ":")) + "\n" for r in rows).encode()


def validate(rows, shared_objects):
    """Returns the reasons the schedule is not a legal C2 schedule. An empty list means it is legal."""
    reasons, coins, gas = [], set(), set()
    previous = -1
    for position, row in enumerate(rows):
        if row["i"] != position:
            reasons.append(f"row {position} has index {row['i']}")
        if row["t_us"] <= previous:
            reasons.append(f"row {position} is not later than the row before it")
        previous = row["t_us"]
        if row["class"] not in CLASSES:
            reasons.append(f"row {position} has class {row['class']!r}")
            continue
        if row["gas"] in gas:
            reasons.append(f"row {position} reuses gas slot {row['gas']}")
        gas.add(row["gas"])
        if row["class"] in TOUCHING_SHARED:
            if not isinstance(row["object"], int) or not 0 <= row["object"] < shared_objects:
                reasons.append(f"row {position} is {row['class']} with coin {row['coin']} and object {row['object']}")
            elif row["class"] == "shared" and row["coin"] is not None:
                reasons.append(f"row {position} is shared with coin {row['coin']} and object {row['object']}")
            elif row["class"] == "mixed" and row["coin"] is None:
                reasons.append(f"row {position} is mixed without a coin")
            elif row["class"] == "mixed" and row["coin"] in coins:
                reasons.append(f"row {position} reuses coin slot {row['coin']}")
            elif row["class"] == "mixed":
                coins.add(row["coin"])
        else:
            if row["object"] is not None or row["coin"] is None:
                reasons.append(f"row {position} is owned with coin {row['coin']} and object {row['object']}")
            elif row["coin"] in coins:
                reasons.append(f"row {position} reuses coin slot {row['coin']}")
            else:
                coins.add(row["coin"])
    return reasons


def contended_share(rows, window_ms=CONTENTION_WINDOW_MS):
    """Share of shared transactions whose previous transaction on the same object was within the window."""
    last, contended, shared = {}, 0, 0
    for row in rows:
        if row["class"] not in TOUCHING_SHARED:
            continue
        shared += 1
        before = last.get(row["object"])
        if before is not None and row["t_us"] - before < window_ms * 1000:
            contended += 1
        last[row["object"]] = row["t_us"]
    return contended / shared if shared else 0.0


def split_by_class(records, rows):
    """Groups client records by the class of the scheduled transaction they belong to."""
    by_class = {name: [] for name in CLASSES}
    for record in records:
        index = record.get("index")
        if isinstance(index, int) and 0 <= index < len(rows):
            by_class[rows[index]["class"]].append(record)
    return by_class


def manifest(seed, rate, shared_fraction, shared_objects, skew, warmup_s, measure_s, rows, blob, mixed_fraction=0.0):
    measure = [r for r in rows if r["phase"] == "measure"]
    shared = [r for r in rows if r["class"] in TOUCHING_SHARED]
    mixed = [r for r in rows if r["class"] == "mixed"]
    per_object = [0] * shared_objects
    for row in shared:
        per_object[row["object"]] += 1
    return {
        "kind": "c2_shared_contention_open_loop",
        "seed": seed,
        "derived_seed": derived_seed(seed, rate, shared_fraction, shared_objects, skew, mixed_fraction),
        "mixed_fraction": mixed_fraction,
        "offered_rate_tps": rate,
        "shared_fraction": shared_fraction,
        "shared_objects": shared_objects,
        "skew": skew,
        "warmup_s": warmup_s,
        "measure_s": measure_s,
        "transactions": len(rows),
        "transactions_in_measure": len(measure),
        "shared_transactions": len(shared) - len(mixed),
        "mixed_transactions": len(mixed),
        "owned_transactions": len(rows) - len(shared),
        "shared_per_object": per_object,
        "hottest_object_share": max(per_object) / len(shared) if shared else 0.0,
        "contended_share": contended_share(rows),
        "contention_window_ms": CONTENTION_WINDOW_MS,
        "coins_needed": len(rows) - len(shared) + len(mixed),
        "gas_coins_needed": len(rows),
        "schedule_sha256": hashlib.sha256(blob).hexdigest(),
    }


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--seed", type=int, required=True)
    parser.add_argument("--rate", type=float, required=True)
    parser.add_argument("--shared-fraction", type=float, required=True)
    parser.add_argument("--shared-objects", type=int, required=True)
    parser.add_argument("--skew", type=float, default=0.0)
    parser.add_argument("--mixed-fraction", type=float, default=0.0)
    parser.add_argument("--warmup-s", type=float, default=30)
    parser.add_argument("--measure-s", type=float, default=120)
    parser.add_argument("--out", required=True)
    a = parser.parse_args()
    rows = generate(a.seed, a.rate, a.shared_fraction, a.shared_objects, a.skew, a.warmup_s, a.measure_s, a.mixed_fraction)
    reasons = validate(rows, a.shared_objects)
    if reasons:
        raise SystemExit("illegal schedule: " + "; ".join(reasons[:3]))
    blob = serialise(rows)
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    (out / "schedule.jsonl").write_bytes(blob)
    (out / "manifest.json").write_text(json.dumps(manifest(a.seed, a.rate, a.shared_fraction, a.shared_objects, a.skew, a.warmup_s, a.measure_s, rows, blob, a.mixed_fraction), indent=1, sort_keys=True) + "\n")
    print(f"{len(rows)} transactions, sha256 {hashlib.sha256(blob).hexdigest()}")


if __name__ == "__main__":
    main()
