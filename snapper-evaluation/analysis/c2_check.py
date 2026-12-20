#!/usr/bin/env python3
"""Checks a C2 schedule directory: the schedule matches its manifest hash and is legal.

Usage: c2_check.py <schedule dir>. Exit status 0 when the schedule is legal.
"""
import hashlib
import json
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import c2_schedule  # noqa: E402


def check(directory):
    blob = (Path(directory) / "schedule.jsonl").read_bytes()
    manifest = json.loads((Path(directory) / "manifest.json").read_text())
    reasons = []
    if hashlib.sha256(blob).hexdigest() != manifest["schedule_sha256"]:
        reasons.append("schedule hash differs from the manifest")
    rows = [json.loads(line) for line in blob.decode().splitlines()]
    if len(rows) != manifest["transactions"]:
        reasons.append("row count differs from the manifest")
    reasons += c2_schedule.validate(rows, manifest["shared_objects"])
    if rows:
        regenerated = c2_schedule.serialise(c2_schedule.generate(
            manifest["seed"], manifest["offered_rate_tps"], manifest["shared_fraction"],
            manifest["shared_objects"], manifest["skew"], manifest["warmup_s"], manifest["measure_s"],
            manifest.get("mixed_fraction", 0.0)))
        if regenerated != blob:
            reasons.append("schedule is not what the generator writes for the manifest parameters")
    return reasons


if __name__ == "__main__":
    problems = check(sys.argv[1])
    for problem in problems:
        print(problem, file=sys.stderr)
    sys.exit(1 if problems else 0)
