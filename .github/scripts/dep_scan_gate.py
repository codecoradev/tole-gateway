#!/usr/bin/env python3
"""Fail the deterministic dependency scan when it found issues.

The cora CLI exits 0 even with findings, so the workflow gate parses the
`cora scan --no-llm --format json` output instead: a non-empty issues array
fails the check. A missing or unreadable scan file also fails — a skipped
scan is not a pass.
"""
import json
import sys


def main() -> int:
    try:
        with open("cora-scan.json", encoding="utf-8") as f:
            data = json.load(f)
    except (OSError, json.JSONDecodeError) as e:
        print(f"::error::deterministic scan output unreadable: {e}")
        return 1
    issues = data.get("issues") or []
    print(
        "deterministic scan: "
        f"files={data.get('files_scanned')} issues={len(issues)}"
    )
    for i in issues[:20]:
        loc = f"{i.get('file', '?')}:{i.get('line', '?')}"
        print(f"  - {i.get('severity', '?')} {i.get('rule', '?')} {loc} "
              f"{str(i.get('message', ''))[:120]}")
    if issues:
        print("::error::the deterministic dependency scan found issues")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
