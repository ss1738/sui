#!/usr/bin/env python3
"""Writes a run config from config.public.json with the sha256 of the binaries you built.

Usage: make_config.py --arm upstream=<dir with sui and sui-node> [--arm observe_shared=<dir>] [--drain-s N] --out config.json

The run scripts refuse to start when a binary does not match the hash in the config, so a run always
names the exact binaries it used.
"""
import argparse
import hashlib
import json
from pathlib import Path

ap = argparse.ArgumentParser()
ap.add_argument("--base", default=str(Path(__file__).with_name("config.public.json")))
ap.add_argument("--arm", action="append", required=True, help="id=<binary directory>")
ap.add_argument("--drain-s", type=int)
ap.add_argument("--out", required=True)
args = ap.parse_args()
cfg = json.load(open(args.base))
dirs = dict(a.split("=", 1) for a in args.arm)
arms = [a for a in cfg["arms"] if a["id"] in dirs]
missing = set(dirs) - {a["id"] for a in arms}
if missing:
    raise SystemExit(f"unknown arm: {sorted(missing)}")
for arm in arms:
    for name in ("sui", "sui-node"):
        arm["binaries"][name] = hashlib.sha256((Path(dirs[arm["id"]]) / name).read_bytes()).hexdigest()
cfg["arms"] = arms
if args.drain_s is not None:
    cfg["drain_s"] = args.drain_s
json.dump(cfg, open(args.out, "w"), indent=1)
