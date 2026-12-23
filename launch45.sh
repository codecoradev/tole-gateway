#!/usr/bin/env bash
# Launch mission #45 — multi-mention fold (tole#969 amendment, #977).
# Run AFTER PR #42 is merged (branch must base on the new origin/develop).
set -uo pipefail
W=/opt/data/wt-gw
cd "$W"
python3 - <<'PY' > /tmp/env45.sh
from pathlib import Path
for line in Path("/opt/data/.env").read_text().splitlines():
    line = line.strip()
    if not line or line.startswith("#") or "=" not in line:
        continue
    k, _, v = line.partition("=")
    if k.strip().startswith(("OPENAI_", "BIFROST_", "ZAI_")) and v.strip():
        print(f'export {k.strip()}={v.strip()!r}')
PY
source /tmp/env45.sh && rm -f /tmp/env45.sh
export OPENAI_MODEL="glm/glm-5.4"
export TOLE_CONTEXT_WINDOW=200000
unset GITHUB_TOKEN GH_TOKEN

git fetch origin develop
git checkout -B feat/mention-fold-45 origin/develop

tole mission --workspace "$W" --sessions-dir "$W/tole-sessions-45" --trust workspace \
  --allow 'gh' --allow 'git' --allow 'git_*' --allow 'run_command' --allow 'todo_write' \
  --allow 'job_*' --allow 'cora' --allow 'write_file' --allow 'edit_file' --allow 'edit' \
  --max-tokens 8000000 --max-minutes 75 --max-steps 300 \
  --verify "$W/gate45.sh" "$(cat "$W/brief45.md")"
echo "MISSION45_EXIT:$? wall=done"
