#!/usr/bin/env python3
"""Per-run C1 report: metrics and validity for one run directory.

Usage: c1_report.py <run dir> <schedule dir> <config.json> <out.json>

Reads the files written by scripts/c1_run_one.sh and the lifecycle client:
  client/transactions.jsonl, client/meta.json, client/validator_checkpoints.jsonl,
  client.rc, shutdown.txt, validator_*.log, client.log, run_meta.json, samples.txt, sys_samples.txt.
Latency is client visible: from the moment the client submits to the moment the transaction
driver returns effects certified by a quorum. A transaction without such a reply is censored and
contributes only a lower bound. All times are microseconds on the client clock.
"""
import json
import math
import re
import sys
from pathlib import Path


def percentile(sorted_values, q):
    """Linear interpolation between order statistics (the common 'type 7' definition)."""
    if not sorted_values:
        return None
    position = (len(sorted_values) - 1) * q
    low = math.floor(position)
    high = math.ceil(position)
    return sorted_values[low] + (sorted_values[high] - sorted_values[low]) * (position - low)


def read_jsonl(path):
    return [json.loads(l) for l in Path(path).read_text().split("\n") if l]


def latency_summary(completed_us, censored_lower_us, label):
    """Percentiles of the completed latencies; a percentile that falls among censored transactions is unresolved."""
    ordered = sorted(completed_us)
    total = len(ordered) + len(censored_lower_us)
    out = {"completed": len(ordered), "censored": len(censored_lower_us)}
    for name, q in (("p50", 0.5), ("p90", 0.9), ("p95", 0.95), ("p99", 0.99)):
        if total == 0:
            out[name + "_ms"] = None
            continue
        # With censored transactions treated as larger than every completed one, the quantile index
        # in the combined sample must still be inside the completed part.
        index = (total - 1) * q
        if math.ceil(index) > len(ordered) - 1:
            out[name + "_ms"] = None
            out[name + "_lower_bound_ms"] = (min(censored_lower_us) if censored_lower_us else 0) / 1000
        else:
            combined = ordered + [float("inf")] * len(censored_lower_us)
            out[name + "_ms"] = percentile(combined, q) / 1000
    out["mean_ms"] = (sum(ordered) / len(ordered) / 1000) if ordered else None
    out["max_ms"] = (ordered[-1] / 1000) if ordered else None
    return out


def parse_cpu_time(text):
    days = 0
    if "-" in text:
        d, text = text.split("-", 1)
        days = int(d)
    parts = [float(p) for p in text.split(":")]
    while len(parts) < 3:
        parts.insert(0, 0.0)
    return days * 86400 + parts[0] * 3600 + parts[1] * 60 + parts[2]


def resources(run, window_epoch):
    """Validator CPU and memory from per-second ps samples, host CPU, network and disk from /proc samples."""
    out = {"validators": None, "host": None}
    start, end = window_epoch
    path = run / "samples.txt"
    if path.exists():
        per = {}
        for line in path.read_text().split("\n"):
            f = line.split()
            if len(f) == 5:
                per.setdefault(f[1], []).append((int(f[0]), int(f[3]), parse_cpu_time(f[4])))
        summary = {}
        for v, rows in sorted(per.items()):
            inside = [r for r in rows if start <= r[0] <= end]
            if len(inside) >= 2:
                span = inside[-1][0] - inside[0][0]
                cpu = inside[-1][2] - inside[0][2]
                summary[v] = {"cores_used": cpu / span if span > 0 else None, "rss_max_mb": max(r[1] for r in inside) / 1024, "samples": len(inside)}
        out["validators"] = summary or None
    path = run / "sys_samples.txt"
    if path.exists():
        rows = []
        for line in path.read_text().split("\n"):
            f = line.split()
            if len(f) == 7 and f[0].isdigit():
                rows.append(tuple(int(x) for x in f))
        inside = [r for r in rows if start <= r[0] <= end]
        if len(inside) >= 2:
            a, b = inside[0], inside[-1]
            span = b[0] - a[0]
            busy = (b[1] - a[1]) - (b[2] - a[2])
            total = b[1] - a[1]
            out["host"] = {
                "cpu_busy_fraction": busy / total if total else None,
                "net_rx_mb_s": (b[3] - a[3]) / span / 1e6,
                "net_tx_mb_s": (b[4] - a[4]) / span / 1e6,
                "disk_read_mb_s": (b[5] - a[5]) * 512 / span / 1e6,
                "disk_write_mb_s": (b[6] - a[6]) * 512 / span / 1e6,
                "samples": len(inside),
            }
    return out


def report(run, schedule_dir, config):
    run, schedule_dir = Path(run), Path(schedule_dir)
    sched = read_jsonl(schedule_dir / "schedule.jsonl")
    sman = json.loads((schedule_dir / "manifest.json").read_text())
    reasons = []
    rm_path = run / "run_meta.json"
    run_meta = json.loads(rm_path.read_text()) if rm_path.exists() else None
    # Committee size: recorded by the run script; runs written before it was recorded had four validators.
    nval = run_meta.get("validators", 4) if run_meta else 4

    def invalid(why):
        reasons.append(why)

    # Accounting.
    records = read_jsonl(run / "client" / "transactions.jsonl")
    meta = json.loads((run / "client" / "meta.json").read_text())
    by_index = {}
    for r in records:
        by_index.setdefault(r.get("index"), []).append(r)
    if len(records) != len(sched):
        invalid(f"{len(records)} transaction records for {len(sched)} scheduled transactions")
    if sorted(k for k in by_index if k is not None) != list(range(len(sched))) or any(len(v) > 1 for v in by_index.values()):
        invalid("transaction indices are not exactly 0..n-1 once each")
    digests = [r.get("digest") for r in records]
    if len(set(digests)) != len(digests):
        invalid("a transaction digest appears more than once")
    if any("t_submit_us" not in r or "t_scheduled_us" not in r for r in records):
        invalid("a record has no submit or scheduled time")
    errored = [r for r in records if "t_quorum_us" not in r]
    if errored:
        invalid(f"{len(errored)} transactions were refused or got no quorum effects")
    failed = [r for r in records if r.get("status_ok") is False]
    if failed:
        invalid(f"{len(failed)} transactions executed with a failure status")

    # Process health.
    rc = (run / "client.rc")
    if not rc.exists() or rc.read_text().strip() != "0":
        invalid("the client did not exit with status 0")
    shutdown = (run / "shutdown.txt").read_text() if (run / "shutdown.txt").exists() else ""
    exits = re.findall(r"^(\d) exit=(\d+)$", shutdown, re.M)
    if len(exits) != nval or any(code != "0" for _, code in exits):
        invalid("a validator did not exit with status 0 or its exit was not recorded")
    panics = 0
    for log in list(run.glob("validator_*.log")) + [run / "client.log"]:
        if log.exists():
            panics += len(re.findall(r"panicked at", log.read_text(errors="replace")))
    if panics:
        invalid(f"{panics} panic lines in validator or client logs")

    # Agreement between validators on every observed checkpoint.
    contents = {}
    for r in read_jsonl(run / "client" / "validator_checkpoints.jsonl"):
        contents.setdefault(r["sequence"], {})[r["validator"]] = r["content_digest"]
    bad = [s for s, v in contents.items() if len(v) != nval or len(set(v.values())) != 1 or None in v.values()]
    if bad or not contents:
        invalid(f"{len(bad)} checkpoints without {nval} equal content digests" if contents else "no checkpoint comparison recorded")

    # Run metadata and binaries.
    if run_meta is None:
        invalid("no run_meta.json")
    else:
        arm = next(a for a in config["arms"] if a["id"] == run_meta["arm"])
        want = arm["binaries"]
        if isinstance(want, str):
            want = next(a for a in config["arms"] if a["id"] == "same_revision_control")["binaries"]
        for name in ("sui", "sui-node"):
            if run_meta["binaries"].get(name) != want[name]:
                invalid(f"binary {name} hash differs from the config")
        if not run_meta.get("host_idle_at_start"):
            invalid("the host was not idle at the start")

    # Generator health: how late the client submitted relative to the schedule.
    lag = sorted(r["t_submit_us"] - r["t_scheduled_us"] for r in records if "t_submit_us" in r and "t_scheduled_us" in r)
    gen = {"lag_p50_ms": percentile(lag, 0.5) / 1000, "lag_p99_ms": percentile(lag, 0.99) / 1000, "lag_max_ms": lag[-1] / 1000} if lag else {}
    if lag and (gen["lag_p99_ms"] > config["generator_lag_p99_ms_max"] or gen["lag_max_ms"] > config["generator_lag_max_ms"]):
        invalid(f"the load generator fell behind its schedule (p99 {gen['lag_p99_ms']:.1f} ms, max {gen['lag_max_ms']:.1f} ms)")

    # Metrics over the measurement cohort: transactions the schedule places in the measure phase.
    phase = {s["i"]: s["phase"] for s in sched}
    measure = [r for r in records if phase.get(r.get("index")) == "measure"]
    ok = [r for r in measure if r.get("status_ok") is True and "t_quorum_us" in r]
    censored = [r for r in measure if "t_quorum_us" not in r]
    end_us = meta["finished_us"]
    completed_us = [r["t_quorum_us"] - r["t_submit_us"] for r in ok]
    censored_lower = [r.get("t_end_us", end_us) - r["t_submit_us"] for r in censored]
    origin = sched and next((r["t_scheduled_us"] - sched[r["index"]]["t_us"] for r in records if "index" in r and "t_scheduled_us" in r), None)
    window_us = (origin + sman["warmup_s"] * 1e6, origin + (sman["warmup_s"] + sman["measure_s"]) * 1e6) if origin is not None else None
    in_window = [r for r in records if window_us and "t_quorum_us" in r and window_us[0] <= r["t_quorum_us"] < window_us[1]]
    buckets = {}
    if window_us:
        for r in in_window:
            buckets[int((r["t_quorum_us"] - window_us[0]) // 1e6)] = buckets.get(int((r["t_quorum_us"] - window_us[0]) // 1e6), 0) + 1
    per_second = [buckets.get(i, 0) for i in range(int(sman["measure_s"]))]
    events = sorted([(r["t_submit_us"], 1) for r in records if "t_submit_us" in r] + [(r["t_quorum_us"], -1) for r in records if "t_quorum_us" in r])
    inflight = peak = 0
    for _, d in events:
        inflight += d
        peak = max(peak, inflight)
    out = {
        "run": str(run),
        "arm": run_meta and run_meta["arm"],
        "validators": nval,
        "seed": run_meta and run_meta["seed"],
        "rate_tps": sman["offered_rate_tps"],
        "valid": not reasons,
        "invalid_reasons": reasons,
        "scheduled": len(sched),
        "measure_transactions": len(measure),
        "offered_measure_tps": len(measure) / sman["measure_s"],
        "goodput_cohort_tps": len(ok) / sman["measure_s"],
        "completions_in_window_tps": len(in_window) / sman["measure_s"],
        "per_second_completions_mean": sum(per_second) / len(per_second) if per_second else None,
        "per_second_completions_min": min(per_second) if per_second else None,
        "per_second_completions_max": max(per_second) if per_second else None,
        "latency_from_submit": latency_summary(completed_us, censored_lower, "submit"),
        "latency_from_schedule": latency_summary([r["t_quorum_us"] - r["t_scheduled_us"] for r in ok], [r.get("t_end_us", end_us) - r["t_scheduled_us"] for r in censored], "schedule"),
        "generator": gen,
        "client_in_flight_peak": peak,
        "panic_lines": panics,
        "checkpoints_compared": len(contents),
        "resources": None,
        "not_collected": ["validator-side queue depth (no metrics endpoint is read; client in-flight peak is reported instead)"],
    }
    if run_meta and window_us:
        epoch0 = meta["unix_us_at_start"] / 1e6
        out["resources"] = resources(run, (epoch0 + window_us[0] / 1e6, epoch0 + window_us[1] / 1e6))
    return out


if __name__ == "__main__":
    run, sched, config_path, out = sys.argv[1:5]
    result = report(run, sched, json.load(open(config_path)))
    json.dump(result, open(out, "w"), indent=1, sort_keys=True)
    print(("VALID" if result["valid"] else "INVALID " + "; ".join(result["invalid_reasons"])), "| goodput", round(result["goodput_cohort_tps"], 2), "tps | p50", result["latency_from_submit"]["p50_ms"], "ms | p99", result["latency_from_submit"]["p99_ms"], "ms")
