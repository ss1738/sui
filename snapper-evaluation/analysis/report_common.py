"""Percentile and interval helpers shared by the C2 and C3 reports."""
import math
import random


def percentile(values, q):
    """Nearest-rank percentile of a non-empty list, q in (0, 100]."""
    if not values:
        raise ValueError("no values")
    ordered = sorted(values)
    rank = max(1, math.ceil(q / 100.0 * len(ordered)))
    return ordered[rank - 1]


def bootstrap_interval(values, q, seed, resamples=1000, level=0.95):
    """Percentile bootstrap interval of the q-th percentile. Deterministic for a seed."""
    if len(values) < 2:
        return None
    rng = random.Random(seed)
    estimates = sorted(percentile([values[rng.randrange(len(values))] for _ in values], q) for _ in range(resamples))
    low = estimates[int(((1 - level) / 2) * resamples)]
    high = estimates[min(resamples - 1, int((1 - (1 - level) / 2) * resamples))]
    return [low, high]


def summarise(latencies_ms, seed):
    if not latencies_ms:
        return {"n": 0}
    return {
        "n": len(latencies_ms),
        "p50_ms": percentile(latencies_ms, 50),
        "p95_ms": percentile(latencies_ms, 95),
        "p99_ms": percentile(latencies_ms, 99),
        "p50_ci_ms": bootstrap_interval(latencies_ms, 50, seed),
        "p99_ci_ms": bootstrap_interval(latencies_ms, 99, seed + 1),
    }
