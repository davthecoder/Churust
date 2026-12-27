#!/usr/bin/env bash
# Run h2spec against Churust and compare with the expected failures.
set -euo pipefail
cd "$(dirname "$0")/../.."

version=2.6.0
case "$(uname -s)" in
Linux)
  os=linux
  sha=157ee0de702e01ad40e752dbf074b366027e550c8e7504f9450da2809e279318
  ;;
Darwin)
  os=darwin
  sha=981cb9f90a6f5e36300063022bd4eb7438d3dcf66d63a146a8541359697d1601
  ;;
*)
  echo "h2spec.sh: unsupported system $(uname -s)" >&2
  exit 1
  ;;
esac

work="$(mktemp -d)"
server=""
cleanup() {
  [ -z "$server" ] || kill "$server" 2>/dev/null || true
  rm -rf "$work"
}
trap cleanup EXIT

curl -sSfL -o "$work/h2spec.tgz" \
  "https://github.com/summerwind/h2spec/releases/download/v$version/h2spec_${os}_amd64.tar.gz"
echo "$sha  $work/h2spec.tgz" | shasum -a 256 -c - >/dev/null
tar -xzf "$work/h2spec.tgz" -C "$work" h2spec

cargo build --locked -p churust-core --example h2spec_server
# Testing someone else's listener would report on the wrong server.
if curl -s -o /dev/null http://127.0.0.1:8080/; then
  echo "h2spec.sh: port 8080 is already in use" >&2
  exit 1
fi
"${CARGO_TARGET_DIR:-target}/debug/examples/h2spec_server" &
server=$!
for _ in $(seq 50); do
  curl -s -o /dev/null http://127.0.0.1:8080/ && break
  sleep 0.1
done

# h2spec exits 1 on any failure; the report decides.
"$work/h2spec" -h 127.0.0.1 -p 8080 -o 5 -j "$work/report.xml" >"$work/out.txt" || true
tail -n 1 "$work/out.txt"
python3 .github/scripts/h2spec_report.py "$work/report.xml" .github/h2spec-expected-failures.txt
