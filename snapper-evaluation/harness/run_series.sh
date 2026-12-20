#!/usr/bin/env bash
# Baseline series behind figures 1 and 2: the 30 upstream runs (6 rates, seeds 101 to 105), one at a time.
# Usage: run_series.sh <output dir>
# Environment: C1_CONFIG (from make_config.py), C1_BIN_DIR (upstream sui and sui-node), C1_CLIENT (the baseline lifecycle client).
# Stops after two invalid runs in a row. Safe to restart: a run whose directory exists is skipped.
set -uo pipefail
P=$(cd "$(dirname "$0")/.." && pwd)
OUT=$(realpath -m "${1:?output directory}")
: "${C1_CONFIG:?}" "${C1_BIN_DIR:?}" "${C1_CLIENT:?}"
export C1_CONFIG C1_BIN_DIR C1_CLIENT
R=$OUT/runs; B=$OUT/bundles; S=$OUT/schedules
mkdir -p "$R" "$B" "$S"; rm -f "$OUT/done" "$OUT/stopped"
bad=0
while read -r run_id seed rate; do
  [ -e "$R/$run_id" ] && continue
  [ -e "$S/seed${seed}_rate${rate}/schedule.jsonl" ] || python3 -I "$P/analysis/c1_schedule.py" --seed "$seed" --rate "$rate" --warmup-s 30 --measure-s 120 --out "$S/seed${seed}_rate${rate}" > /dev/null
  ( while true; do ps -C lifecycle -o rss=,vsz=,nlwp=,time= | awk -v t="$(date +%s)" '{print t, $1, $2, $3, $4}'; sleep 1; done ) > "$R/$run_id.client_samples.txt" &
  sampler=$!
  "$P/harness/run_one_baseline.sh" upstream "$seed" "$rate" "$S/seed${seed}_rate${rate}" "$R/$run_id" > "$R/$run_id.driver.log" 2>&1
  rc=$?
  kill "$sampler" 2>/dev/null
  mkdir -p "$B/$run_id"
  python3 -I "$P/analysis/c1_report.py" "$R/$run_id" "$S/seed${seed}_rate${rate}" "$C1_CONFIG" "$B/$run_id/report.json" > "$B/$run_id/report.txt" 2>&1
  valid=$(python3 -I -c "import json,sys;print(json.load(open(sys.argv[1]))['valid'])" "$B/$run_id/report.json" 2>/dev/null || echo error)
  # Compact bundle: everything needed to recompute the report except the large raw logs, whose hashes are listed.
  d=$R/$run_id
  for f in client/transactions.jsonl client/validator_checkpoints.jsonl; do gzip -c "$d/$f" > "$B/$run_id/$(basename "$f").gz"; done
  cp "$d/run_meta.json" "$d/client/meta.json" "$d/client.rc" "$d/shutdown.txt" "$d/client.log" "$d/samples.txt" "$d/sys_samples.txt" "$B/$run_id/" 2>/dev/null
  cp "$R/$run_id.client_samples.txt" "$R/$run_id.driver.log" "$B/$run_id/"
  ( cd "$d"; sha256sum validator_*.log client/checkpoints.jsonl client/transactions.jsonl client/validator_checkpoints.jsonl ) > "$B/$run_id/large_files.sha256"
  printf '%s\t%s\t%s\n' "$run_id" "$rc" "$valid" >> "$OUT/status.tsv"
  if [ "$valid" = "True" ]; then bad=0; else bad=$((bad+1)); fi
  if [ $bad -ge 2 ]; then touch "$OUT/stopped"; break; fi
  sleep 5
done < "$P/workloads/series_runs.txt"
touch "$OUT/done"
