#!/usr/bin/env bash
# Self-check for lab-core-matches.sh.
set -u
check="$(dirname "$0")/lab-core-matches.sh"
fail=0
expect() {
  bash "$check" "$2" "$3"
  got=$?
  if [ "$got" != "$1" ]; then
    echo "lab-core-matches.sh $2 $3: exit $got, expected $1"
    fail=1
  fi
}
expect 0 0.5.0 '^0.5.0'
expect 0 0.5.1 '^0.5.0' # patch release: the published lab still resolves it
expect 1 0.6.0 '^0.5.0' # a forgotten bump would split users across two cores
expect 0 1.2.0 '^1.0.0'
expect 1 1.0.0 '^0.5.0'
expect 0 1.0.0-rc.2 '^1.0.0-rc.1'
expect 0 1.0.0 '^1.0.0-rc.1'
exit $fail
