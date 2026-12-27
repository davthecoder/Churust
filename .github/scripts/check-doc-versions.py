#!/usr/bin/env python3
"""Fail when a documented `churust*` version differs from the workspace version."""

import pathlib
import re
import sys

# A dependency line, `cargo add churust@…`, and the sentence naming the series
# the book documents.
PATTERN = re.compile(
    r'(?:\bchurust[\w-]*(?:\s*=\s*(?:"|\{[^}\n]*?\bversion\s*=\s*")[=^~]?|@)'
    r"|[Cc]urrent series documented[^*\n]*\*\*)(\d+\.\d+)"
)
PLACES = ("examples", "churust*/src", "README.md", "book/src")
SUFFIXES = {".md", ".rs", ".toml"}


def main(root: pathlib.Path) -> int:
    manifest = (root / "Cargo.toml").read_text(encoding="utf-8")
    section = manifest.split("[workspace.package]", 1)[1]
    expected = re.search(r'^version\s*=\s*"(\d+\.\d+)', section, re.M)[1]

    files = []
    for place in PLACES:
        for path in root.glob(place):
            files.extend(path.rglob("*") if path.is_dir() else [path])

    stale = matched = 0
    for path in sorted(files):
        if path.suffix not in SUFFIXES or "target" in path.parts:
            continue
        for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
            for found in PATTERN.findall(line):
                matched += 1
                if found != expected:
                    stale += 1
                    print(f"{path.relative_to(root)}:{number}: found {found}, expected {expected}")
    # Finding nothing means the pattern or the places are wrong, not that all
    # is well.
    print(f"{matched} versions checked, {stale} stale")
    return 1 if stale or not matched else 0


if __name__ == "__main__":
    sys.exit(main(pathlib.Path(sys.argv[1] if len(sys.argv) > 1 else ".").resolve()))
