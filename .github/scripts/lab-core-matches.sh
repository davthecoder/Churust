#!/usr/bin/env bash
# Usage: lab-core-matches.sh <core version> <published churust-lab's core requirement>
# Succeeds when both are on the same semver-compatible line.
set -euo pipefail
line() {
  local major minor
  IFS=. read -r major minor _ <<<"${1#^}"
  if [ "$major" = 0 ]; then echo "0.$minor"; else echo "$major"; fi
}
[ "$(line "$1")" = "$(line "$2")" ]
