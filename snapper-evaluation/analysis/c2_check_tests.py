#!/usr/bin/env python3
"""Negative controls for c2_check.py: a schedule directory is accepted only when it is the one the
generator writes for its manifest, and legal. Prints a JSON summary and exits 1 on a failed expectation."""
import hashlib
import json
import shutil
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import c2_check  # noqa: E402
import c2_schedule  # noqa: E402


def make(directory):
    rows = c2_schedule.generate(3, 20.0, 0.5, 4, 1.0, 2, 8)
    blob = c2_schedule.serialise(rows)
    Path(directory).mkdir(parents=True)
    (Path(directory) / "schedule.jsonl").write_bytes(blob)
    manifest = c2_schedule.manifest(3, 20.0, 0.5, 4, 1.0, 2, 8, rows, blob)
    (Path(directory) / "manifest.json").write_text(json.dumps(manifest))
    return rows


def rewrite(directory, rows, keep_hash):
    blob = c2_schedule.serialise(rows)
    (Path(directory) / "schedule.jsonl").write_bytes(blob)
    if not keep_hash:
        manifest = json.loads((Path(directory) / "manifest.json").read_text())
        manifest["schedule_sha256"] = hashlib.sha256(blob).hexdigest()
        manifest["transactions"] = len(rows)
        (Path(directory) / "manifest.json").write_text(json.dumps(manifest))


def case_bytes(d, rows):
    path = Path(d) / "schedule.jsonl"
    path.write_bytes(path.read_bytes().replace(b'"owned"', b'"shared"', 1))


def case_coin_reuse(d, rows):
    owned = [r for r in rows if r["class"] == "owned"]
    owned[1]["coin"] = owned[0]["coin"]
    rewrite(d, rows, keep_hash=False)


def case_object_out_of_range(d, rows):
    shared = [r for r in rows if r["class"] == "shared"]
    shared[0]["object"] = 9
    rewrite(d, rows, keep_hash=False)


def case_manifest_parameter(d, rows):
    path = Path(d) / "manifest.json"
    manifest = json.loads(path.read_text())
    manifest["skew"] = 0.0
    path.write_text(json.dumps(manifest))


def case_truncated(d, rows):
    rewrite(d, rows[:-1], keep_hash=False)


CASES = {
    "clean": (lambda d, rows: None, False),
    "bytes_changed_after_hashing": (case_bytes, True),
    "coin_slot_reused": (case_coin_reuse, True),
    "shared_object_out_of_range": (case_object_out_of_range, True),
    "manifest_parameter_changed": (case_manifest_parameter, True),
    "schedule_truncated_and_rehashed": (case_truncated, True),
}


def main():
    failures, results = 0, {}
    for name, (change, must_fail) in CASES.items():
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root) / "s"
            rows = make(directory)
            change(directory, rows)
            reasons = c2_check.check(directory)
        ok = bool(reasons) == must_fail
        results[name] = {"ok": ok, "reasons": reasons[:2]}
        failures += not ok
    print(json.dumps({"cases": len(CASES), "failed": failures, "results": results}, indent=1, sort_keys=True))
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
