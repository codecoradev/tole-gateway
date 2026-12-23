#!/usr/bin/env python3
"""Fail the deterministic dependency scan on issues in the PR's changed files.

The cora CLI exits 0 even with findings, so the workflow gate parses the
`cora scan --no-llm --format json` output instead. Only issues whose file is
in the PR's changed set count — the scan runs over the whole tree, and the
base may carry pre-existing findings a dependency bump must not answer for.
An unreadable scan file still fails: a skipped scan is not a pass.
"""
import json
import sys

CHANGED = "/tmp/changed_files.txt"
SCAN = "cora-scan.json"


def changed_files() -> set:
    try:
        with open(CHANGED, encoding="utf-8") as f:
            return {line.strip() for line in f if line.strip()}
    except OSError as e:
        print(f"::error::changed-file list unreadable: {e}")
        sys.exit(1)


def main() -> int:
    try:
        with open(SCAN, encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, json.JSONDecodeError) as e:
        print(f"::error::deterministic scan output unreadable: {e}")
        return 1
    files = changed_files()
    issues = [
        i for i in (data.get("issues") or []) if i.get("file", "") in files
    ]
    print(
        "deterministic scan: "
        f"files={data.get('files_scanned')} "
        f"issues={len(data.get('issues') or [])} "
        f"in-changed-files={len(issues)}"
    )
    for i in issues[:20]:
        loc = f"{i.get('file', '?')}:{i.get('line', '?')}"
        print(f"  - {i.get('severity', '?')} {i.get('rule', '?')} {loc} "
              f"{str(i.get('message', ''))[:120]}")
    if issues:
        print("::error::the deterministic dependency scan found issues in "
              "the changed files")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
