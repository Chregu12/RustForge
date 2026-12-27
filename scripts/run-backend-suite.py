#!/usr/bin/env python3
"""Run a Cargo suite, requiring an explicit success for each backend case."""
import json
import os
from pathlib import Path
import re
import subprocess
import sys

CASES = Path(__file__).with_name("required-backend-tests.json")
RESULT = re.compile(r"^test (.+?) \.\.\. (ok|ignored|FAILED)(?:, .*)?$")
SUMMARY = re.compile(r"^test result: ok\. (\d+) passed; 0 failed;")
SKIPPED = re.compile(
    r"^\s*(?:(?:warn(?:ing)?|note)\s*:\s*)?\[?skip(?:ping|ped)?\]?(?=\s|:|$)"
    r"|(?:^|\s)skip(?:ping|ped)?[\s:]+test_",
    re.IGNORECASE,
)


def verify(transcript, expected):
    if not expected or len(set(expected)) != len(expected):
        raise ValueError("Expected a nonempty list of distinct required test names")
    passed = set()
    in_binary = 0
    captured = False
    for line in transcript.splitlines():
        if line == "successes:" or line == "failures:":
            captured = True
        if line.startswith("test result:"):
            captured = False
            summary = SUMMARY.match(line)
            if not summary:
                raise ValueError("Cargo did not report a clean test result")
            if int(summary[1]) < in_binary:
                raise ValueError("Cargo summary reports fewer passing tests than required results")
            in_binary = 0
        if SKIPPED.search(line):
            raise ValueError("A backend test skipped its round trip")
        if captured:
            continue
        match = RESULT.fullmatch(line.strip())
        if match and match[1] in expected:
            if match[2] != "ok" or match[1] in passed:
                raise ValueError(f"Expected one passing result for {match[1]}")
            passed.add(match[1])
            in_binary += 1
    missing = sorted(set(expected) - passed)
    if missing:
        raise ValueError("Missing successful tests\n" + "\n".join(missing))
    if in_binary:
        raise ValueError("Incomplete Cargo test summary")


def main(args):
    suites = json.loads(CASES.read_text(encoding="utf-8"))
    if len(args) < 2 or args[0] not in suites:
        print(f"Usage: {Path(__file__).name} <suite> <cargo test arguments>", file=sys.stderr)
        return 2
    suite, *options = args
    expected = suites[suite]
    if "--" not in options:
        options.append("--")
    # With capture enabled, libtest prints one complete line per test.
    # Show captured diagnostics only to the verifier. Successful tests may
    # print configuration and must not put it into the public job log.
    command = ["cargo", "test", "--locked", *options, "--show-output", "--format", "pretty"]
    env = dict(os.environ, CARGO_TERM_COLOR="never")
    env.pop("RUST_TEST_NOCAPTURE", None)
    print(f"Checking {len(expected)} required {suite} backend tests", flush=True)
    run = subprocess.run(command, env=env, stdout=subprocess.PIPE, encoding="utf-8", errors="replace")
    captured = False
    for line in run.stdout.splitlines():
        if line == "successes:":
            captured = True
        elif line == "failures:" or line.startswith("test result:"):
            captured = False
        if not captured:
            print(line)
    if run.returncode:
        return run.returncode
    try:
        verify(run.stdout, expected)
    except ValueError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(f"Verified all {len(expected)} required {suite} tests")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
