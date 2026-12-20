#!/usr/bin/env bash
# Observer run behind figure 3: 574 transactions at 20 tx/s, half shared-input (136 shared, 147 mixed, 291 owned).
# Usage: run_observer.sh <output dir>
# Environment: C1_CONFIG (from make_config.py --drain-s 20, arm observe_shared), C1_BIN_DIR (binaries built from the package source tree),
# C1_CLIENT (the mixed lifecycle client). Writes <output dir>/runs/observe_shared and the endpoint report.
set -uo pipefail
P=$(cd "$(dirname "$0")/.." && pwd)
OUT=$(realpath -m "${1:?output directory}")
: "${C1_CONFIG:?}" "${C1_BIN_DIR:?}" "${C1_CLIENT:?}"
export C1_CONFIG C1_BIN_DIR C1_CLIENT C2_SHARED_OBJECTS=4
mkdir -p "$OUT/runs"
python3 -I "$P/analysis/c2_schedule.py" --seed 1 --rate 20 --shared-fraction 0.5 --shared-objects 4 --skew 1.0 --mixed-fraction 0.5 --warmup-s 5 --measure-s 25 --out "$OUT/schedule"
"$P/harness/run_one_observer.sh" observe_shared 1 20 "$OUT/schedule" "$OUT/runs/observe_shared" > "$OUT/driver.log" 2>&1
python3 -I "$P/analysis/endpoints_report.py" "$OUT/runs/observe_shared" "$OUT/endpoints.json"
