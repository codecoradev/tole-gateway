#!/usr/bin/env bash
# Gate for mission #45 — multi-mention fold. Exit 0 = all green.
set -u
cd /opt/data/wt-gw
FAIL=0
say() { echo "GATE45_FAIL: $1"; FAIL=1; }

cargo fmt --all -- --check >/dev/null 2>&1 || say "fmt"

cargo clippy --workspace --all-targets -j 3 -- -D warnings >/dev/null 2>&1 || say "clippy"

cargo test --workspace -j 3 >/tmp/gate45_tests.log 2>&1 || say "tests"
grep -q "0 failed" /tmp/gate45_tests.log || say "tests nonzero failures"

git diff --cached --quiet && git diff --quiet || say "uncommitted changes"

grep -q "discussions" crates/tole-gateway/src/tole_client.rs || say "discussions client missing"
grep -q "parse_all" crates/tole-gateway/src/mentions.rs || say "parse_all missing"
grep -q "gateway.discussion" crates/tole-gateway/src/config.rs || say "discussion config missing"
grep -q "gateway.discussion" config.example.toml || say "config.example.toml gateway.discussion missing"
grep -qi "fold" README.md || say "README fold missing"
grep -q "#45" CHANGELOG.md || say "CHANGELOG #45 missing"

if [ "$FAIL" -eq 0 ]; then echo "GATE45:0 all checks green"; else exit 1; fi
