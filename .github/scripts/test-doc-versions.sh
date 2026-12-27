#!/usr/bin/env bash
# Tests check-doc-versions.py against small throwaway trees.
set -euo pipefail
script="$(cd "$(dirname "$0")" && pwd)/check-doc-versions.py"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT
mkdir -p "$root/examples/a" "$root/book/src" "$root/churust/src"
printf '[workspace.package]\nversion = "0.6.0"\n' >"$root/Cargo.toml"

expect() { # status label
  local got=0
  python3 "$script" "$root" >/dev/null || got=$?
  [ "$got" = "$1" ] || { echo "FAIL $2: exit $got, expected $1" >&2; exit 1; }
}

printf 'churust = "0.6"\nchurust-json = { version = "0.6.0" }\nserde = { version = "1" }\n' >"$root/examples/a/Cargo.toml"
expect 0 "current and third-party versions"
printf '# churust = "0.5"\n' >"$root/examples/a/Cargo.toml"
expect 1 "stale short form in an example"
rm "$root/examples/a/Cargo.toml"
printf 'churust-json = { version = "0.2" }\n' >"$root/book/src/x.md"
expect 1 "stale table form for a plugin crate in the book"
rm "$root/book/src/x.md"
printf '//! churust      = { features = ["fs"], version = "0.5" }\n' >"$root/churust/src/lib.rs"
expect 1 "stale crate docs with version after features"
rm "$root/churust/src/lib.rs"
printf 'churust = "0.6"\n' >"$root/examples/a/Cargo.toml"
printf 'cargo add churust@0.5\n' >"$root/book/src/x.md"
expect 1 "stale cargo add"
printf 'Current series documented here: **0.5.x**.\n' >"$root/book/src/x.md"
expect 1 "stale series line"
rm "$root/book/src/x.md" "$root/examples/a/Cargo.toml"
expect 1 "nothing to check"
echo "check-doc-versions: ok"
