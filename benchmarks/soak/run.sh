#!/usr/bin/env bash
# Soak the server for HOURS (fractions allowed) and judge the result.
set -euo pipefail
cd "$(dirname "$0")"

hours=${1:?usage: run.sh HOURS}
seconds=$(awk -v h="$hours" 'BEGIN { printf "%d", h * 3600 }')
[ "$seconds" -ge 60 ] || {
  echo "run.sh: at least one minute" >&2
  exit 1
}

cargo build --release --locked
if curl -s -o /dev/null http://127.0.0.1:8090/; then
  echo "run.sh: port 8090 is already in use" >&2
  exit 1
fi

out=out/$(date +%Y%m%d-%H%M%S)
mkdir -p "$out"
server=""
load=""
cleanup() {
  [ -z "$load" ] || kill "$load" 2>/dev/null || true
  [ -z "$server" ] || kill "$server" 2>/dev/null || true
}
trap cleanup EXIT

./target/release/server >"$out/server.log" 2>&1 &
server=$!
sleep 1
./target/release/load "$out/stats" >"$out/load.log" 2>&1 &
load=$!

open_descriptors() {
  if [ -d "/proc/$1/fd" ]; then
    find "/proc/$1/fd" -mindepth 1 | wc -l
  else
    lsof -p "$1" -Ff | grep -c '^f[0-9]'
  fi
}

started=$(date +%s)
for minute in $(seq $((seconds / 60))); do
  sleep $((started + minute * 60 - $(date +%s)))
  kill -0 "$server" 2>/dev/null || {
    echo "run.sh: the server exited; see $out/server.log" >&2
    exit 1
  }
  kill -0 "$load" 2>/dev/null || {
    echo "run.sh: the load generator exited; see $out/load.log" >&2
    exit 1
  }
  [ -f "$out/samples.csv" ] ||
    echo "seconds,rss_kb,fds,$(head -n 1 "$out/stats")" >"$out/samples.csv"
  rss=$(ps -o rss= -p "$server" | tr -d ' ')
  fds=$(open_descriptors "$server" | tr -d ' ')
  echo "$((minute * 60)),$rss,$fds,$(tail -n 1 "$out/stats")" | tee -a "$out/samples.csv"
done

echo "results in benchmarks/soak/$out"
python3 verdict.py "$out/samples.csv" "$out/server.log"
