#!/usr/bin/env bash
# PreToolUse hook for Bash: org-specific command policy. stdin = {"tool_name","tool_input":{"command"}...}
cmd=$(python3 -c 'import json,sys; print(json.load(sys.stdin)["tool_input"].get("command",""))')
case "$cmd" in
  *"prod"*|*"--context=production"*) echo "Commands touching production are not allowed from the agent." >&2; exit 2 ;;
esac
exit 0
