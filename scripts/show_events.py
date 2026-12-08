"""Pretty-print `vector --output-format stream-json` events (debug helper)."""
import json, sys
for line in sys.stdin:
    try:
        e = json.loads(line)
    except ValueError:
        print("RAW", line.rstrip()); continue
    t = e["type"]
    if t == "tool_end":
        print("END  ", e["name"], "ERR" if e["is_error"] else "ok ", "|", e["output"][:160].replace("\n", " / "))
    elif t == "tool_start":
        print("START", f'[{e["agent"]}]', e["name"], json.dumps(e["input"])[:90])
    elif t == "permission_denied":
        print("DENY ", e["tool"], "-", e["reason"])
    elif t == "result":
        print("RESULT", "error" if e["is_error"] else "ok", "-", e["result"][:300])
    elif t in ("notice", "assistant_text"):
        print(t.upper(), e.get("message") or e.get("text"))
