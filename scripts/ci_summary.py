"""Summarize a cargo test log, including partial results from failed runs."""

import re
import sys


def summarize(lines):
    build = "Unavailable"
    passed = failed = ignored = 0
    seconds = 0.0
    suites = 0
    for line in lines:
        line = re.sub(r"\x1b\[[0-9;]*m", "", line).strip()
        if match := re.match(r"Finished `test` profile .* target\(s\) in ([\d.hms ]+)$", line):
            build = match[1]
        match = re.fullmatch(
            r"test result: (?:ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; "
            r"\d+ measured; \d+ filtered out; finished in ([\d.]+)s", line,
        )
        if match:
            suites += 1
            passed += int(match[1])
            failed += int(match[2])
            ignored += int(match[3])
            seconds += float(match[4])
    tests = f"{seconds:.2f}s" if suites else "Unavailable"
    return (
        "| Build | Test time | Completed suites | Passed | Failed | Ignored |\n"
        "|---|---|---:|---:|---:|---:|\n"
        f"| {build} | {tests} | {suites} | {passed} | {failed} | {ignored} |"
    )


if __name__ == "__main__":
    print(summarize(sys.stdin))
