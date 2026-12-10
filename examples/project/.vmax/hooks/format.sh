#!/usr/bin/env bash
# PostToolUse hook: auto-format the edited file. Output is shown to the model.
f=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["tool_input"].get("file_path",""))')
case "$f" in
  *.rs) rustfmt --edition 2021 "$f" 2>&1 ;;
  *.py) command -v ruff >/dev/null && ruff format -q "$f" ;;
  *.ts|*.tsx|*.js) command -v npx >/dev/null && npx --no-install prettier -w "$f" >/dev/null 2>&1 ;;
esac
exit 0
