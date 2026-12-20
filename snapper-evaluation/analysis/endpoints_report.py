#!/usr/bin/env python3
"""Certificate and ordering times of each transaction, per class, from the validator logs of one run.

Usage: endpoints_report.py <run dir> [<output.json>]

Needs validator_<i>.log with observation on and client/{meta.json,transactions.jsonl}, all on one host.
For each transaction and class it reports the time from client submission to the quorum-th validator
seeing the certificate (view=received) and to the quorum-th validator observing the ordering
(view=committed), their maximum (both ready, the paper's endpoint), and the gap between them. A
transaction is certified only if a quorum of validators logged a certificate, so a class that the
observer never registers (shared transactions with SNAPPER_OBSERVE_SHARED unset) is reported as
unregistered and has no times. The report also lists every fast decision logged for a transaction of
class `mixed`, which must be none: such a transaction is decided by its anchor.

This is an observation of timestamps. It executes nothing early, takes no sequential comparator and
makes no claim about a gain, so `mechanism_measured` is always false. Nothing here contacts a network.
"""
import json
import re
import sys
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from report_common import percentile  # noqa: E402

TS = re.compile(r"^(\d{4}-\d\d-\d\dT[\d:.]+)Z")
CERT = re.compile(r"view=received event=certificate tx=(\S+)")
FAST = re.compile(r"view=received event=decision tx=(\S+) decision=\w+ path=Fast")
ORDERED = re.compile(r"view=committed event=ordered tx=(\S+)")


def ms(line):
    match = TS.match(line)
    if not match:
        return None
    return datetime.fromisoformat(match.group(1)).replace(tzinfo=timezone.utc).timestamp() * 1000.0


def parse_validator(path):
    cert, ordered, fast = {}, {}, set()
    for line in Path(path).read_text(errors="replace").splitlines():
        t = ms(line)
        if t is None:
            continue
        for pattern, store in ((CERT, cert), (ORDERED, ordered)):
            match = pattern.search(line)
            if match:
                store.setdefault(match.group(1), t)
        match = FAST.search(line)
        if match:
            fast.add(match.group(1))
    return cert, ordered, fast


def quorum_time(times, quorum):
    """The quorum-th smallest time, or None when fewer validators logged one."""
    ordered = sorted(times)
    return ordered[quorum - 1] if len(ordered) >= quorum else None


def stats(values):
    if not values:
        return {"n": 0}
    return {"n": len(values), "p50_ms": round(percentile(values, 50), 3), "p95_ms": round(percentile(values, 95), 3),
            "max_ms": round(max(values), 3)}


def report(run, validators=4, quorum=3):
    run = Path(run)
    meta = json.loads((run / "client" / "meta.json").read_text())
    base_ms = meta["unix_us_at_start"] / 1000.0
    logs = [parse_validator(run / f"validator_{i}.log") for i in range(validators)]
    fast_seen = set().union(*(fast for _, _, fast in logs))
    per_class, problems = {}, []
    for line in (run / "client" / "transactions.jsonl").read_text().splitlines():
        row = json.loads(line)
        if "index" not in row or not row.get("t_quorum_us") or not row.get("status_ok"):
            continue
        cls = row.get("class", "owned")
        entry = per_class.setdefault(cls, {"certified_ms": [], "ordered_ms": [], "both_ms": [], "gap_ms": [],
                                           "offered": 0, "unregistered": 0})
        entry["offered"] += 1
        digest = row["digest"]
        submit = base_ms + row["t_submit_us"] / 1000.0
        cert_q = quorum_time([c[digest] for c, _, _ in logs if digest in c], quorum)
        order_q = quorum_time([o[digest] for _, o, _ in logs if digest in o], quorum)
        if cls == "mixed" and digest in fast_seen:
            problems.append(f"mixed transaction {digest} has a fast decision")
        if cert_q is None or order_q is None:
            entry["unregistered"] += 1
            continue
        entry["certified_ms"].append(cert_q - submit)
        entry["ordered_ms"].append(order_q - submit)
        entry["both_ms"].append(max(cert_q, order_q) - submit)
        entry["gap_ms"].append(order_q - cert_q)
    classes = {}
    for cls, entry in sorted(per_class.items()):
        classes[cls] = {"offered": entry["offered"], "unregistered": entry["unregistered"],
                        "submit_to_certificate": stats(entry["certified_ms"]),
                        "submit_to_ordered": stats(entry["ordered_ms"]),
                        "submit_to_both_ready": stats(entry["both_ms"]),
                        "ordered_minus_certificate": stats(entry["gap_ms"])}
    return problems, {"mechanism_measured": False,
                      "note": "timestamps of an observation; no early execution, no sequential comparator, no gain claim",
                      "classes": classes}


if __name__ == "__main__":
    issues, summary = report(sys.argv[1])
    text = json.dumps({"problems": issues, "report": summary}, indent=1, sort_keys=True)
    if len(sys.argv) > 2:
        Path(sys.argv[2]).write_text(text + "\n")
    else:
        print(text)
    sys.exit(1 if issues else 0)
