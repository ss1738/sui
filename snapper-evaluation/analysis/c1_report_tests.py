#!/usr/bin/env python3
"""Tests of c1_report.py and c1_aggregate.py on synthetic runs with known answers, and negative controls.

Usage: c1_report_tests.py <config.json> <out.json>

Each synthetic run has latencies, resources and failures chosen here. The expected values are computed
with the standard library (statistics.quantiles) and by counting, independently of c1_report.py.
Each injected defect must make the run invalid with a specific reason, and each metric control must
move the metric by the amount injected.
"""
import copy
import json
import shutil
import statistics
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import c1_aggregate  # noqa: E402
import c1_report  # noqa: E402
import c1_schedule  # noqa: E402

WARMUP, MEASURE, RATE = 5, 20, 50
UNIX0 = 1_800_000_000.0


def latency_of(k):
    """Known latency in microseconds of the k-th measure transaction. All values are distinct and spread
    over 10 ms to 110 ms, so that interpolation between order statistics changes the percentiles."""
    return 10_000 + (k * 7919) % 100_003


def build(root: Path, config, seed=1, arm="upstream", shift_us=0, edit=None, validators=4, record_validators=True):
    """Writes a synthetic run directory and its schedule directory; edit(run, state) injects one defect."""
    rows = c1_schedule.generate(seed, RATE, WARMUP, MEASURE)
    sdir = root / f"sched{seed}"
    sdir.mkdir(parents=True, exist_ok=True)
    blob = c1_schedule.serialise(rows)
    (sdir / "schedule.jsonl").write_bytes(blob)
    (sdir / "manifest.json").write_text(json.dumps(c1_schedule.manifest(seed, RATE, WARMUP, MEASURE, rows, blob)))
    run = root / f"run_{arm}_{seed}_{len(list(root.iterdir()))}"
    (run / "client").mkdir(parents=True)
    origin = 2_000_000
    records, k = [], 0
    for r in rows:
        measure = r["phase"] == "measure"
        latency = (latency_of(k) if measure else 5_000_000) + shift_us
        k += measure
        scheduled = origin + r["t_us"]
        submit = scheduled + 300
        records.append({"digest": f"d{r['i']}", "path": "driver", "t_submit_us": submit, "t_quorum_us": submit + latency, "status_ok": True, "index": r["i"], "t_scheduled_us": scheduled})
    finished = origin + (WARMUP + MEASURE + 10) * 1_000_000
    state = {"records": records, "meta": {"unix_us_at_start": int(UNIX0 * 1e6), "finished_us": finished}, "rc": "0", "exits": [f"{i} exit=0" for i in range(validators)],
             "validator_log": "INFO started\n", "client_log": "transfers\n", "checkpoints": [{"validator": v, "sequence": s, "content_digest": f"c{s}"} for s in range(5) for v in range(validators)],
             "run_meta": {"arm": arm, "seed": seed, "rate_tps": RATE, "host_idle_at_start": True, "binaries": dict(next(a for a in config["arms"] if a["id"] == arm)["binaries"] if isinstance(next(a for a in config["arms"] if a["id"] == arm)["binaries"], dict) else next(a for a in config["arms"] if a["id"] == "same_revision_control")["binaries"])},
             "origin": origin, "lag_us": None}
    if record_validators:
        state["run_meta"]["validators"] = validators
    if edit:
        edit(run, state)
    (run / "client" / "transactions.jsonl").write_text("".join(json.dumps(r) + "\n" for r in state["records"]))
    (run / "client" / "meta.json").write_text(json.dumps(state["meta"]))
    (run / "client" / "validator_checkpoints.jsonl").write_text("".join(json.dumps(r) + "\n" for r in state["checkpoints"]))
    if state["rc"] is not None:
        (run / "client.rc").write_text(state["rc"] + "\n")
    (run / "shutdown.txt").write_text("".join(e + "\n" for e in state["exits"]))
    for v in range(validators):
        (run / f"validator_{v}.log").write_text(state["validator_log"])
    (run / "client.log").write_text(state["client_log"])
    if state["run_meta"] is not None:
        (run / "run_meta.json").write_text(json.dumps(state["run_meta"]))
    # Resources: each validator uses 0.5 core (1 CPU second per 2 s), 500 MB; a spike before the window must not count.
    start = UNIX0 + origin / 1e6
    lines, sys_lines = [], []
    for e in range(int(start) - 20, int(start) + WARMUP + MEASURE + 5):
        for v in range(validators):
            cpu = int((e - int(start)) * 0.5) + (1000 if e < start + WARMUP - 1 else 0)
            lines.append(f"{e} {v} {100 + v} {512000} {cpu // 3600:02d}:{cpu % 3600 // 60:02d}:{cpu % 60:02d}")
        t = e - (int(start) - 20)
        sys_lines.append(f"{e} {100 * t} {60 * t} {1_000_000 * t} {2_000_000 * t} {1000 * t} {2000 * t}")
    (run / "samples.txt").write_text("\n".join(lines) + "\n")
    (run / "sys_samples.txt").write_text("\n".join(sys_lines) + "\n")
    return run, sdir, rows


def oracle(rows, shift_us=0):
    lat = sorted((latency_of(k) + shift_us) / 1000 for k in range(sum(r["phase"] == "measure" for r in rows)))
    cuts = statistics.quantiles(lat, n=100, method="inclusive")
    return {"p50": cuts[49], "p95": cuts[94], "p99": cuts[98], "n_measure": len(lat)}


def main(config_path, out_path):
    config = json.load(open(config_path))
    root = Path(tempfile.mkdtemp(prefix="c1rep-"))
    result = {"checks": [], "negative_controls": [], "aggregate_controls": []}

    def check(name, ok, detail=""):
        result["checks"].append({"check": name, "ok": bool(ok), "detail": str(detail)})

    # Positive control against the independent oracle.
    run, sdir, rows = build(root, config)
    rep = c1_report.report(run, sdir, config)
    ex = oracle(rows)
    lat = rep["latency_from_submit"]
    check("clean run is valid", rep["valid"], rep["invalid_reasons"])
    for q in ("p50", "p95", "p99"):
        check(f"{q} equals the stdlib quantile", abs(lat[q + "_ms"] - ex[q]) < 1e-9, f"{lat[q + '_ms']} vs {ex[q]}")
    check("goodput equals measure count over measure seconds", abs(rep["goodput_cohort_tps"] - ex["n_measure"] / MEASURE) < 1e-9)
    # Independent count of completions inside the measure window, from the raw generated times.
    origin = 2_000_000
    lo, hi = origin + WARMUP * 1e6, origin + (WARMUP + MEASURE) * 1e6
    counted, k = 0, 0
    for r in rows:
        measure = r["phase"] == "measure"
        done = origin + r["t_us"] + 300 + ((latency_of(k) if measure else 5_000_000))
        k += measure
        counted += lo <= done < hi
    check("completions in the window match an independent count", abs(rep["completions_in_window_tps"] - counted / MEASURE) < 1e-9, f"{rep['completions_in_window_tps']} vs {counted / MEASURE}")
    res = rep["resources"]
    cores = [v["cores_used"] for v in res["validators"].values()]
    check("validator cores used is 0.5 despite a CPU spike before the window", all(abs(c - 0.5) < 0.06 for c in cores), cores)
    check("validator rss is 500 MB", all(abs(v["rss_max_mb"] - 500) < 1 for v in res["validators"].values()))
    h = res["host"]
    check("host cpu busy fraction is 0.4", abs(h["cpu_busy_fraction"] - 0.4) < 1e-9, h)
    check("host network is 1 MB/s in and 2 MB/s out", abs(h["net_rx_mb_s"] - 1) < 1e-6 and abs(h["net_tx_mb_s"] - 2) < 1e-6)
    check("host disk write is 1.024 MB/s", abs(h["disk_write_mb_s"] - 1.024) < 1e-6 and abs(h["disk_read_mb_s"] - 0.512) < 1e-6)
    check("generator lag is 0.3 ms", abs(rep["generator"]["lag_p50_ms"] - 0.3) < 1e-9)
    again = c1_report.report(run, sdir, config)
    check("the report is deterministic", json.dumps(rep, sort_keys=True) == json.dumps(again, sort_keys=True))

    # Defects: each must make the run invalid with a named reason.
    def d(name, edit, expect):
        r, s, _ = build(root, config, edit=edit)
        out = c1_report.report(r, s, config)
        hit = (not out["valid"]) and any(expect in x for x in out["invalid_reasons"])
        result["negative_controls"].append({"control": name, "detected": hit, "expected": expect, "reasons": out["invalid_reasons"]})

    d("client exits with status 1", lambda r, s: s.update(rc="1"), "client did not exit")
    d("client exit code not recorded", lambda r, s: s.update(rc=None), "client did not exit")
    d("a validator exits with status 1", lambda r, s: s["exits"].__setitem__(2, "2 exit=1"), "validator did not exit")
    d("only three validator exits recorded", lambda r, s: s["exits"].pop(), "validator did not exit")
    d("a panic line in a validator log", lambda r, s: s.update(validator_log="thread 'x' panicked at src/a.rs:1:1\n"), "panic lines")
    d("one transaction record is missing", lambda r, s: s["records"].pop(100), "transaction records for")
    d("a digest is duplicated", lambda r, s: s["records"][11].update(digest=s["records"][10]["digest"]), "digest appears more than once")
    d("an index is skipped", lambda r, s: s["records"][50].update(index=9999), "indices are not exactly")
    d("a transaction got no quorum effects", lambda r, s: (s["records"][60].pop("t_quorum_us"), s["records"][60].update(error="timeout")), "refused or got no quorum")
    d("a transaction executed with a failure status", lambda r, s: s["records"][70].update(status_ok=False), "failure status")
    d("one validator serves a different checkpoint digest", lambda r, s: s["checkpoints"][3].update(content_digest="other"), "equal content digests")
    d("no checkpoint comparison recorded", lambda r, s: s.update(checkpoints=[]), "no checkpoint comparison")

    # Committee size 7: a clean run is valid, and defects specific to the larger committee are caught.
    def n7(name, edit, expect, validators=7, record=True):
        r, s, _ = build(root, config, edit=edit, validators=validators, record_validators=record)
        out = c1_report.report(r, s, config)
        hit = (not out["valid"]) and any(expect in x for x in out["invalid_reasons"])
        result["negative_controls"].append({"control": name, "detected": hit, "expected": expect, "reasons": out["invalid_reasons"]})

    r7, s7, rw7 = build(root, config, validators=7)
    rep7 = c1_report.report(r7, s7, config)
    check("a clean seven-validator run is valid and reports seven validators", rep7["valid"] and rep7["validators"] == 7 and len(rep7["resources"]["validators"]) == 7, rep7["invalid_reasons"])
    r4, s4, _ = build(root, config, validators=4, record_validators=False)
    rep4 = c1_report.report(r4, s4, config)
    check("a run whose metadata has no committee size is read as four validators", rep4["valid"] and rep4["validators"] == 4, rep4["invalid_reasons"])
    n7("a seven-validator run records only six exits", lambda r, s: s["exits"].pop(), "validator did not exit")
    n7("a seven-validator run has a checkpoint comparison from six validators", lambda r, s: s.update(checkpoints=[c for c in s["checkpoints"] if c["validator"] != 6]), "equal content digests")
    n7("the metadata says seven validators but four exits were recorded", lambda r, s: s.update(exits=s["exits"][:4]), "validator did not exit")
    n7("a four-validator run whose metadata says seven", lambda r, s: s["run_meta"].update(validators=7), "validator did not exit", validators=4)
    n7("the seventh validator serves a different checkpoint digest", lambda r, s: [c.update(content_digest="other") for c in s["checkpoints"] if c["validator"] == 6 and c["sequence"] == 2], "equal content digests")
    d("the generator submits 60 ms late throughout", lambda r, s: [x.update(t_submit_us=x["t_submit_us"] + 60000, t_quorum_us=x["t_quorum_us"] + 60000) for x in s["records"]], "fell behind")
    d("one submission is 500 ms late", lambda r, s: s["records"][40].update(t_submit_us=s["records"][40]["t_submit_us"] + 500000, t_quorum_us=s["records"][40]["t_quorum_us"] + 500000), "fell behind")
    d("sui-node differs from the config hash", lambda r, s: s["run_meta"]["binaries"].update({"sui-node": "00" * 32}), "binary sui-node hash differs")
    d("run_meta.json is missing", lambda r, s: s.update(run_meta=None), "no run_meta")
    d("the host was not idle at the start", lambda r, s: s["run_meta"].update(host_idle_at_start=False), "host was not idle")

    # Metric sensitivity: the metric must move by the injected amount.
    def metric(name, shift=0, edit=None, expect=None):
        r, s, rw = build(root, config, shift_us=shift, edit=edit)
        out = c1_report.report(r, s, config)
        ok, detail = expect(out, oracle(rw, shift))
        result["negative_controls"].append({"control": name, "detected": bool(ok), "expected": "metric responds", "reasons": detail})

    metric("every latency shifted by 7 ms moves p50 and p99 by 7 ms", 7000, None,
           lambda o, e: (abs(o["latency_from_submit"]["p50_ms"] - e["p50"]) < 1e-9 and abs(o["latency_from_submit"]["p99_ms"] - e["p99"]) < 1e-9 and abs(e["p50"] - oracle(rows)["p50"] - 7) < 1e-9, o["latency_from_submit"]["p50_ms"]))

    def censor(r, s):
        measure = [x for x in s["records"] if x["index"] >= 0][-1100:]
        for x in measure[::10][:60]:
            x.pop("t_quorum_us")
            x["error"] = "timeout"
            x["t_end_us"] = x["t_submit_us"] + 60_000_000

    metric("6 percent of measure transactions censored: p99 is unresolved and a lower bound is given, p50 is not", 0, censor,
           lambda o, e: (o["latency_from_submit"]["p99_ms"] is None and o["latency_from_submit"].get("p99_lower_bound_ms", 0) >= 60000 and o["latency_from_submit"]["p50_ms"] is not None and not o["valid"], (o["latency_from_submit"]["p99_ms"], o["latency_from_submit"].get("p99_lower_bound_ms"))))

    def drop_half(r, s):
        for x in s["records"][::2]:
            x.pop("t_quorum_us")
            x["error"] = "dropped"

    metric("half of the transactions never complete: goodput halves", 0, drop_half,
           lambda o, e: (abs(o["goodput_cohort_tps"] - e["n_measure"] / 2 / MEASURE) < 0.05 * e["n_measure"] / MEASURE, o["goodput_cohort_tps"]))

    def slow_warmup(r, s):
        pass

    metric("warm-up transactions take 5 s, measure percentiles are unaffected", 0, slow_warmup,
           lambda o, e: (abs(o["latency_from_submit"]["p99_ms"] - e["p99"]) < 1e-9, o["latency_from_submit"]["p99_ms"]))

    # Aggregation with hand-computed answers.
    def agg_case(name, ok, detail=""):
        result["aggregate_controls"].append({"control": name, "detected": bool(ok), "detail": str(detail)})

    iv = c1_aggregate.interval([1, 2, 3, 4, 5])
    agg_case("interval of 1..5 is 3 with half width 2.776 * 1.5811 / sqrt(5) = 1.9629", abs(iv["mean"] - 3) < 1e-12 and abs(iv["ci95"][0] - 1.03706) < 1e-4 and abs(iv["ci95"][1] - 4.96294) < 1e-4, iv["ci95"])
    check_one = c1_aggregate.interval([7.0])
    agg_case("a single value has no interval", check_one["ci95"] is None and check_one["n"] == 1)
    agg_case("no values gives no mean", c1_aggregate.interval([None, None])["mean"] is None)

    reports, expected_p50 = [], []
    for seed in (1, 2, 3, 4, 5):
        for arm, shift in (("upstream", 0), ("same_revision_control", 2500)):
            r, s, rw = build(root, config, seed=seed, arm=arm, shift_us=shift + seed * 100)
            reports.append(c1_report.report(r, s, config))
            if arm == "upstream":
                expected_p50.append(oracle(rw, shift + seed * 100)["p50"])
    agg = c1_aggregate.aggregate("upstream", reports)
    paired = [p for p in agg["paired"] if p["arm"] == "same_revision_control"][0]
    pm = paired["latency_p50_ms_difference"]
    agg_case("a constant 2.5 ms shift gives a paired p50 difference of 2.5 ms with zero width", abs(pm["mean"] - 2.5) < 1e-9 and pm["n"] == 5 and pm["half_width"] < 1e-9, pm["mean"])
    cell = [c for c in agg["cells"] if c["arm"] == "upstream"][0]
    agg_case("seed-to-seed variation appears in the cell interval (shift of 100 us per seed) and the cell mean equals the mean of independent per-seed quantiles", cell["latency_p50_ms"]["sd"] > 0.1 and abs(cell["latency_p50_ms"]["mean"] - sum(expected_p50) / 5) < 1e-9, (cell["latency_p50_ms"]["mean"], sum(expected_p50) / 5))

    bad = copy.deepcopy(reports)
    bad[0]["valid"] = False
    bad[0]["invalid_reasons"] = ["injected"]
    agg2 = c1_aggregate.aggregate("upstream", bad)
    c2 = [c for c in agg2["cells"] if c["arm"] == "upstream"][0]
    agg_case("an invalid run is excluded and listed", c2["latency_p50_ms"]["n"] == 4 and len(agg2["excluded_runs"]) == 1 and agg2["excluded_runs"][0]["reasons"] == ["injected"])
    p2 = [p for p in agg2["paired"] if p["arm"] == "same_revision_control"][0]
    agg_case("a pair is formed only for seeds valid in both arms", p2["paired_seeds"] == [2, 3, 4, 5], p2["paired_seeds"])

    result["all_passed"] = all(c["ok"] for c in result["checks"]) and all(c["detected"] for c in result["negative_controls"]) and all(c["detected"] for c in result["aggregate_controls"])
    json.dump(result, open(out_path, "w"), indent=1, sort_keys=True)
    for c in result["checks"]:
        if not c["ok"]:
            print("FAILED CHECK", c["check"], c["detail"])
    for c in result["negative_controls"] + result["aggregate_controls"]:
        if not c["detected"]:
            print("MISSED", c["control"], c.get("reasons", c.get("detail")))
    print(f"checks {sum(c['ok'] for c in result['checks'])}/{len(result['checks'])}, negative controls {sum(c['detected'] for c in result['negative_controls'])}/{len(result['negative_controls'])}, aggregate {sum(c['detected'] for c in result['aggregate_controls'])}/{len(result['aggregate_controls'])}")
    shutil.rmtree(root, ignore_errors=True)
    sys.exit(0 if result["all_passed"] else 1)


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
