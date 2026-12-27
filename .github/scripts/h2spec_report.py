#!/usr/bin/env python3
"""Compare an h2spec JUnit report with the list of expected failures.

Usage: h2spec_report.py REPORT.xml EXPECTED.txt
"""

import re
import sys
import xml.etree.ElementTree as ElementTree

LINE = re.compile(r"^(?P<case>.+?) :: (?P<name>.+?)\s+#\s+(?P<flaky>flaky\s+)?https://\S+$")


def main(report_path: str, expected_path: str) -> int:
    with open(report_path, encoding="utf-8", errors="replace") as file:
        # h2spec puts raw frame bytes in failure text, which XML forbids.
        xml = re.sub(r"[\x00-\x08\x0b\x0c\x0e-\x1f]", "", file.read())

    failed = {}
    for case in ElementTree.fromstring(xml).iter("testcase"):
        key = f'{case.get("package")} :: {case.get("classname")}'
        broke = case.find("failure") is not None or case.find("error") is not None
        failed[key] = failed.get(key, False) or broke

    problems = []
    if not failed:
        problems.append("the report holds no test cases")

    expected = {}
    with open(expected_path, encoding="utf-8") as file:
        for line in file.read().splitlines():
            if not line.strip() or line.startswith("#"):
                continue
            found = LINE.match(line)
            if found:
                expected[f'{found["case"]} :: {found["name"]}'] = bool(found["flaky"])
            else:
                problems.append(f"no upstream link: {line}")

    for key, broke in failed.items():
        if broke and key not in expected:
            problems.append(f"unexpected failure: {key}")
    for key, flaky in expected.items():
        if failed and key not in failed:
            problems.append(f"listed but not in the report: {key}")
        elif failed and not flaky and not failed[key]:
            problems.append(f"listed but not failing, remove it: {key}")

    for problem in problems:
        print(problem)
    print(f"{len(failed)} cases, {sum(failed.values())} failed, {len(problems)} problems")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:3]))
