#!/usr/bin/env bash
# One run (C1 owned-only schedule, or a C2 schedule when C2_SHARED_OBJECTS is set): four validators of one arm, one schedule, the lifecycle client with --driver and --schedule.
# Committee size from C1_VALIDATORS (default 4). Writes run_meta.json (arm, validators, binary and client hashes, host idle check) and per-second host samples. Usage:
#   c1_run_one.sh <arm> <seed> <rate> <schedule dir> <run dir>
# Environment: C1_CONFIG (config.json), C1_BIN_DIR (directory holding the arm's sui, sui-node), C1_CLIENT (lifecycle binary with --schedule and --no-object-views).
set -uo pipefail
arm=$1 seed=$2 rate=$3 sched=$4 run=$5
CONFIG=${C1_CONFIG:?} BIN=${C1_BIN_DIR:?} CLIENT=${C1_CLIENT:?}
N=${C1_VALIDATORS:-4}
IDS=$(seq 0 $((N-1)))
export SUI_PROTOCOL_CONFIG_CHAIN_OVERRIDE=mainnet

# The binaries must be the ones named in the config.
for name in sui sui-node; do
  want=$(python3 -I -c "
import json,sys
c=json.load(open('$CONFIG'))
a=[x for x in c['arms'] if x['id']=='$arm'][0]
b=a['binaries']
if isinstance(b,str): b=[x for x in c['arms'] if x['id']=='same_revision_control'][0]['binaries']
print(b['$name'])")
  have=$(sha256sum "$BIN/$name" | cut -d' ' -f1)
  [ "$want" = "$have" ] || { echo "binary hash mismatch for $name in arm $arm"; exit 3; }
done
if [ -n "${C2_SHARED_OBJECTS:-}" ]; then
  python3 -I "$(dirname "$0")/../analysis/c2_check.py" "$sched" || { echo "schedule check failed"; exit 3; }
else
  python3 -I "$(dirname "$0")/../analysis/c1_validate.py" check "$sched" >/dev/null || { echo "schedule check failed"; exit 3; }
fi
pgrep -x 'sui-node|cargo|rustc' >/dev/null && { echo "the host is not idle"; exit 1; }
[ -e "$run" ] && { echo "exists: $run"; exit 1; }
mkdir -p "$run/net"; ulimit -n 65536
start_epoch=$(date +%s)

# Arm environment from the config.
mapfile -t arm_env < <(python3 -I -c "
import json
c=json.load(open('$CONFIG'))
a=[x for x in c['arms'] if x['id']=='$arm'][0]
for k,v in a['env'].items(): print(f'{k}={v}')")
NODE_ENV=(HTTPS_PROXY=http://127.0.0.1:9 HTTP_PROXY=http://127.0.0.1:9 NO_PROXY=127.0.0.1,localhost RUST_LOG=info NO_COLOR=1 "${arm_env[@]}")

"$BIN/sui" genesis --working-dir "$run/net" --write-config "$run/template.yaml" >/dev/null 2>&1 || exit 1
cp "$run/template.yaml" "$run/genesis-config.yaml"
sed -i "s/^  protocol_version: [0-9]*$/  protocol_version: 145/" "$run/genesis-config.yaml"
"$BIN/sui" genesis --working-dir "$run/net" --from-config "$run/genesis-config.yaml" --committee-size $N >"$run/genesis.log" 2>&1 || exit 1
mapfile -t configs < <(grep -l "^consensus-config:" "$run"/net/*.yaml | grep -v fullnode | sort)
[ "${#configs[@]}" = "$N" ] || exit 1
for c in "${configs[@]}"; do
  awk '/^zklogin-oauth-providers:/{print "zklogin-oauth-providers: {}"; skip=1; next} skip && /^[^ -]/{skip=0} !skip' "$c" >"$c.tmp" && mv "$c.tmp" "$c"
done
pids=()
for i in $IDS; do
  env "${NODE_ENV[@]}" "$BIN/sui-node" --config-path "${configs[$i]}" >"$run/validator_$i.log" 2>&1 &
  pids+=($!)
done
( while true; do
    for i in $IDS; do ps -o pid=,rss=,time= -p "${pids[$i]}" 2>/dev/null | awk -v t="$(date +%s)" -v v="$i" '{print t, v, $1, $2, $3}'; done
    sleep 1
  done ) >"$run/samples.txt" &
sampler=$!
( while true; do
    read -r _ u n s i io irq sirq st _ < /proc/stat
    net=$(awk '/:/ && $1!="lo:" {sub(":"," ",$0); rx+=$2; tx+=$10} END{print rx+0, tx+0}' /proc/net/dev)
    dsk=$(awk '$3 ~ /^(nvme[0-9]+n[0-9]+|sd[a-z]+|xvd[a-z]+)$/ {r+=$6; w+=$10} END{print r+0, w+0}' /proc/diskstats)
    echo "$(date +%s) $((u+n+s+i+io+irq+sirq+st)) $((i+io)) $net $dsk"
    sleep 1
  done ) >"$run/sys_samples.txt" &
syssampler=$!
# Every 5 s, per thread of every validator: cumulative run time, time spent runnable but waiting for a CPU
# (run delay) and timeslice count from the kernel's schedstat, then the host CPU pressure line.
# Fields: epoch, validator, tid, thread name, run_ns, delay_ns, timeslices.
( while true; do
    t=$(date +%s)
    for i in $IDS; do
      awk -v t="$t" -v v="$i" -v p="${pids[$i]}" '{ n=split(FILENAME, a, "/"); tid=a[n-1]; c=""; getline c < ("/proc/" p "/task/" tid "/comm"); close("/proc/" p "/task/" tid "/comm"); print t, v, tid, c, $1, $2, $3 }' /proc/"${pids[$i]}"/task/*/schedstat 2>/dev/null
    done
    echo "$t psi $(head -n 1 /proc/pressure/cpu)" >> "$run/psi_samples.txt"
    sleep 5
  done ) >"$run/sched_samples.txt" &
schedsampler=$!
for _ in $(seq 1 120); do [ "$(grep -l "SuiNode started" "$run"/validator_*.log | wc -l)" = "$N" ] && break; sleep 1; done
sleep 5
drain=$(python3 -I -c "import json;print(json.load(open('$CONFIG'))['drain_s'])")
# Cumulative CPU time of every thread of every validator, before and after the load, so that the CPU of
# one thread name can be compared between arms. Fields: validator, thread name, utime and stime in ticks.
thread_snapshot() {
  for i in $IDS; do
    for t in /proc/"${pids[$i]}"/task/*; do
      [ -r "$t/stat" ] || continue
      awk -v v="$i" '{ line=$0; sub(/^[0-9]+ \(/, "", line); name=line; sub(/\).*/, "", name); sub(/.*\) /, "", line); n=split(line, f, " "); print v, name, f[12], f[13] }' "$t/stat"
    done
  done
}
thread_snapshot >"$run/threads_before.txt"
timeout 3600 "$CLIENT" --genesis "$run/net/genesis.blob" --keystore "$run/net/sui.keystore" --out "$run/client" \
  --seed "$seed" --schedule "$sched/schedule.jsonl" --drain-secs "$drain" --driver --no-object-views ${C2_SHARED_OBJECTS:+--shared-objects $C2_SHARED_OBJECTS} >"$run/client.log" 2>&1
echo $? >"$run/client.rc"
thread_snapshot >"$run/threads_after.txt"
kill "$sampler" "$syssampler" "$schedsampler" 2>/dev/null
kill -INT "${pids[@]}" 2>/dev/null
for i in $IDS; do
  for _ in $(seq 1 60); do kill -0 "${pids[$i]}" 2>/dev/null || break; sleep 1; done
  kill -0 "${pids[$i]}" 2>/dev/null && kill -9 "${pids[$i]}"
  wait "${pids[$i]}" 2>/dev/null; echo "$i exit=$?" >>"$run/shutdown.txt"
done
rm -rf "$run/net/authorities_db" "$run/net/consensus_db"
python3 -I - "$arm" "$seed" "$rate" "$sched" "$run" "$BIN" "$CLIENT" "$CONFIG" "$start_epoch" "$N" <<'PY'
import hashlib, json, sys
arm, seed, rate, sched, run, binp, client, config, start, validators = sys.argv[1:11]
digest = lambda p: hashlib.sha256(open(p, "rb").read()).hexdigest()
json.dump({"arm": arm, "seed": int(seed), "rate_tps": float(rate), "start_epoch": int(start),
           "host_idle_at_start": True, "validators": int(validators),
           "binaries": {"sui": digest(binp + "/sui"), "sui-node": digest(binp + "/sui-node")},
           "client": digest(client), "config_sha256": digest(config),
           "schedule_sha256": json.load(open(sched + "/manifest.json"))["schedule_sha256"]},
          open(run + "/run_meta.json", "w"), indent=1, sort_keys=True)
PY
echo "$run rc=$(cat "$run/client.rc") $(tail -n 1 "$run/client.log")"
