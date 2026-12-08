// The chat panel. Everything from the agent is escaped before formatting; the page runs with a
// strict Content-Security-Policy (no remote content, scripts only with this nonce).

export function chatHtml(cspSource: string, nonce: string): string {
  return `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src ${cspSource} data:; style-src ${cspSource} 'unsafe-inline'; script-src 'nonce-${nonce}';">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<style>
  :root { --accent: #22d3ee; --violet: #a78bfa; --pink: #f472b6; }
  body { margin: 0; padding: 0; font-family: var(--vscode-font-family); font-size: var(--vscode-font-size); color: var(--vscode-foreground); display: flex; flex-direction: column; height: 100vh; }
  #log { flex: 1; overflow-y: auto; padding: 8px 10px 4px; }
  .msg { margin: 6px 0 10px; line-height: 1.45; word-wrap: break-word; }
  .user { background: var(--vscode-input-background); border-left: 2px solid var(--accent); padding: 6px 8px; border-radius: 4px; white-space: pre-wrap; }
  .assistant::before { content: "✦"; color: var(--violet); margin-right: 6px; }
  .assistant p { margin: 4px 0; display: inline; }
  .assistant .md > :first-child { display: inline; }
  .tag { font-weight: 600; margin-right: 4px; color: var(--pink); }
  pre { background: var(--vscode-textCodeBlock-background); padding: 6px 8px; border-radius: 4px; overflow-x: auto; white-space: pre; }
  code { font-family: var(--vscode-editor-font-family); font-size: 0.95em; }
  :not(pre) > code { background: var(--vscode-textCodeBlock-background); padding: 0 3px; border-radius: 3px; }
  .tool { border: 1px solid var(--vscode-panel-border); border-radius: 4px; margin: 6px 0; font-size: 0.92em; }
  .tool summary { cursor: pointer; padding: 3px 8px; list-style: none; display: flex; gap: 6px; align-items: baseline; }
  .tool summary::-webkit-details-marker { display: none; }
  .tool .dot { color: var(--accent); } .tool.ok .dot { color: var(--vscode-testing-iconPassed, #4ade80); } .tool.err .dot { color: var(--vscode-errorForeground); }
  .tool .name { font-weight: 600; } .tool .arg { opacity: .75; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
  .tool pre { margin: 0; border-radius: 0 0 4px 4px; max-height: 260px; overflow: auto; }
  .add { color: var(--vscode-gitDecoration-addedResourceForeground, #4ade80); } .del { color: var(--vscode-gitDecoration-deletedResourceForeground, #f87171); } .hunk { color: var(--accent); }
  .card { border: 1px solid var(--vscode-editorWarning-foreground, #facc15); border-radius: 6px; padding: 8px; margin: 8px 0; }
  .card.plan { border-color: var(--accent); }
  .card h4 { margin: 0 0 6px; } .card .why { opacity: .75; font-size: .9em; margin: 4px 0; }
  .card pre { max-height: 300px; }
  .row { display: flex; gap: 6px; flex-wrap: wrap; margin-top: 6px; }
  button { background: var(--vscode-button-background); color: var(--vscode-button-foreground); border: none; padding: 4px 10px; border-radius: 3px; cursor: pointer; }
  button.secondary { background: var(--vscode-button-secondaryBackground); color: var(--vscode-button-secondaryForeground); }
  button:disabled { opacity: .5; cursor: default; }
  .notice { opacity: .7; font-size: .9em; white-space: pre-wrap; }
  .error { color: var(--vscode-errorForeground); white-space: pre-wrap; }
  .todos { font-size: .92em; margin: 6px 0; } .todos .done { text-decoration: line-through; opacity: .6; } .todos .doing { font-weight: 600; }
  #bar { display: flex; align-items: center; gap: 8px; padding: 2px 10px; font-size: .85em; opacity: .85; min-height: 18px; }
  #spin { color: var(--violet); display: none; } #spin.on { display: inline; }
  #composer { display: flex; gap: 6px; padding: 6px 10px 10px; border-top: 1px solid var(--vscode-panel-border); }
  textarea { flex: 1; resize: none; min-height: 38px; max-height: 200px; background: var(--vscode-input-background); color: var(--vscode-input-foreground); border: 1px solid var(--vscode-input-border, transparent); border-radius: 4px; padding: 6px; font-family: inherit; font-size: inherit; }
  textarea:focus { outline: 1px solid var(--vscode-focusBorder); }
  table { border-collapse: collapse; margin: 4px 0; } td, th { border: 1px solid var(--vscode-panel-border); padding: 2px 6px; }
</style>
</head>
<body>
<div id="log"></div>
<div id="bar"><span id="spin">✦ Working…</span><span id="stats"></span></div>
<div id="composer">
  <textarea id="input" placeholder="Ask Venus… (/ for commands, @file to attach, Shift+Enter for a new line)"></textarea>
  <button id="go">Send</button>
</div>
<script nonce="${nonce}">
const vscode = acquireVsCodeApi();
const log = document.getElementById("log");
const input = document.getElementById("input");
const go = document.getElementById("go");
const spin = document.getElementById("spin");
const stats = document.getElementById("stats");
const streaming = {};   // agent -> {el, text}
const tools = {};       // tool id -> element
let running = false;

function esc(s) { return String(s ?? "").replace(/[&<>"']/g, c => ({"&":"&amp;","<":"&lt;",">":"&gt;","\\"":"&quot;","'":"&#39;"}[c])); }
function near() { return log.scrollHeight - log.scrollTop - log.clientHeight < 80; }
function add(el) { const stick = near(); log.appendChild(el); if (stick) log.scrollTop = log.scrollHeight; return el; }
function div(cls, html) { const d = document.createElement("div"); d.className = cls; if (html !== undefined) d.innerHTML = html; return d; }

// Small, safe markdown: input is escaped first, then a few constructs are formatted.
function md(src) {
  const blocks = [];
  let s = esc(src).replace(/\`\`\`(\\w*)\\n([\\s\\S]*?)(\`\`\`|$)/g, (_, lang, code) => { blocks.push('<pre><code>' + code.replace(/\\n$/, "") + '</code></pre>'); return "\\u0000" + (blocks.length - 1) + "\\u0000"; });
  const lines = s.split("\\n"); const out = []; let inList = false, inTable = false;
  for (let l of lines) {
    if (/^\\|.*\\|\\s*$/.test(l)) {
      if (/^\\|[\\s:|-]+\\|\\s*$/.test(l)) continue;
      const cells = l.trim().slice(1, -1).split("|").map(c => "<td>" + inline(c.trim()) + "</td>").join("");
      if (!inTable) { out.push("<table>"); inTable = true; }
      out.push("<tr>" + cells + "</tr>"); continue;
    } else if (inTable) { out.push("</table>"); inTable = false; }
    const li = l.match(/^\\s*(?:[-*]|\\d+\\.)\\s+(.*)/);
    if (li) { if (!inList) { out.push("<ul>"); inList = true; } out.push("<li>" + inline(li[1]) + "</li>"); continue; }
    if (inList) { out.push("</ul>"); inList = false; }
    const h = l.match(/^(#{1,4})\\s+(.*)/);
    if (h) { out.push("<b>" + inline(h[2]) + "</b><br>"); continue; }
    out.push(l.trim() === "" ? "<br>" : inline(l) + "<br>");
  }
  if (inList) out.push("</ul>"); if (inTable) out.push("</table>");
  return out.join("").replace(/\\u0000(\\d+)\\u0000(<br>)?/g, (_, i) => blocks[+i])
    .replace(/(<br>)+(<table>|<pre>)/g, "$2").replace(/(<\\/table>|<\\/pre>)(<br>)+/g, "$1")
    .replace(/(<br>){2,}/g, "<br>").replace(/<br>$/, "");
}
function inline(s) {
  return s.replace(/\`([^\`]+)\`/g, "<code>$1</code>")
          .replace(/\\*\\*([^*]+)\\*\\*/g, "<b>$1</b>")
          .replace(/(^|[^*])\\*([^*]+)\\*/g, "$1<i>$2</i>")
          .replace(/\\[([^\\]]+)\\]\\((https?:[^)\\s]+)\\)/g, '<a href="$2">$1</a>');
}
function diffHtml(d) {
  return esc(d).split("\\n").map(l => l.startsWith("@@") ? '<span class="hunk">' + l + "</span>" : (l.startsWith("+") && !l.startsWith("+++")) ? '<span class="add">' + l + "</span>" : (l.startsWith("-") && !l.startsWith("---")) ? '<span class="del">' + l + "</span>" : l).join("\\n");
}
function tag(agent) { return agent && agent !== "main" ? '<span class="tag">[' + esc(agent) + ']</span>' : ""; }
function short(name, input) {
  const p = (k) => input && typeof input[k] === "string" ? input[k] : null;
  return p("file_path") || p("command") || p("pattern") || p("query") || p("url") || p("description") || p("name") || (name === "ApplyPatch" ? "patch" : JSON.stringify(input || {}).slice(0, 80));
}

function onEvent(e) {
  switch (e.type) {
    case "text_delta": {
      let s = streaming[e.agent];
      if (!s) { s = streaming[e.agent] = { el: add(div("msg assistant", tag(e.agent) + '<span class="md"></span>')), text: "" }; }
      s.text += e.text; s.el.querySelector(".md").innerHTML = md(s.text); if (near()) log.scrollTop = log.scrollHeight;
      break;
    }
    case "stream_reset": { const s = streaming[e.agent]; if (s) { s.text = ""; s.el.querySelector(".md").innerHTML = ""; } break; }
    case "assistant_text": {
      const s = streaming[e.agent]; delete streaming[e.agent];
      if (s) s.el.querySelector(".md").innerHTML = md(e.text);
      else add(div("msg assistant", tag(e.agent) + '<span class="md">' + md(e.text) + "</span>"));
      break;
    }
    case "tool_start": {
      delete streaming[e.agent];
      if (e.name === "TodoWrite") {
        const items = (e.input.todos || []).map(t => '<div class="' + (t.status === "completed" ? "done" : t.status === "in_progress" ? "doing" : "") + '">' + (t.status === "completed" ? "☒" : t.status === "in_progress" ? "◐" : "☐") + " " + esc(t.content) + "</div>").join("");
        add(div("todos", "<b>Todos</b>" + items)); break;
      }
      const d = document.createElement("details"); d.className = "tool";
      d.innerHTML = '<summary><span class="dot">⏺</span>' + tag(e.agent) + '<span class="name">' + esc(e.name) + '</span><span class="arg">' + esc(short(e.name, e.input)) + "</span></summary><pre></pre>";
      tools[e.id] = add(d); break;
    }
    case "tool_end": {
      const d = tools[e.id]; if (!d) break;
      d.classList.add(e.is_error ? "err" : "ok");
      const isDiff = ["Edit", "Write", "ApplyPatch"].includes(e.name) && !e.is_error;
      d.querySelector("pre").innerHTML = isDiff ? diffHtml(e.output) : esc(e.output);
      if (e.is_error || isDiff || e.name === "Diagnostics" || e.name === "Check") d.open = isDiff ? false : e.is_error;
      break;
    }
    case "permission_denied": add(div("msg error", tag(e.agent) + "✗ " + esc(e.tool) + ": " + esc(e.reason))); break;
    case "team_message": if (e.from !== "user") add(div("msg notice", "✉ " + esc(e.from) + " → " + esc(e.to) + "\\n" + esc(e.text))); break;
    case "notice": add(div("msg notice", esc(e.message))); break;
    case "compacted": add(div("msg notice", "⟳ context compacted: ~" + e.before_tokens + " → ~" + e.after_tokens + " tokens")); break;
    case "agent_status": if (e.agent === "main") setRunning(e.status === "running"); break;
  }
}

function setRunning(on) { running = on; spin.classList.toggle("on", on); go.textContent = on ? "Stop" : "Send"; }

function approval(r) {
  const c = div("card");
  const preview = r.preview ? '<pre>' + diffHtml(r.preview.length > 6000 ? r.preview.slice(0, 6000) + "\\n…" : r.preview) + "</pre>" : "";
  c.innerHTML = "<h4>Permission required</h4><div>" + tag(r.agent) + "<b>" + esc(r.tool) + "</b> " + esc(r.summary) + '</div><div class="why">' + esc(r.reason) + "</div>" + preview +
    '<div class="row"><button data-d="once">Allow</button><button data-d="always" class="secondary">Always allow ' + esc(r.rule) + '</button><button data-d="deny" class="secondary">Deny…</button>' + (r.preview ? '<button data-d="diff" class="secondary">Open diff</button>' : "") + "</div>";
  c.querySelectorAll("button").forEach(b => b.addEventListener("click", () => {
    const d = b.dataset.d;
    if (d === "diff") { vscode.postMessage({ type: "openDiff", requestId: r.requestId, preview: r.preview, title: r.tool + " " + r.summary }); return; }
    if (d === "deny" && !c.querySelector("textarea")) {
      const t = document.createElement("textarea"); t.placeholder = "What should it do instead? (optional, Enter to send)";
      c.appendChild(t); t.focus();
      t.addEventListener("keydown", ev => { if (ev.key === "Enter" && !ev.shiftKey) { ev.preventDefault(); finish("deny", t.value); } });
      b.textContent = "Deny"; return;
    }
    finish(d, c.querySelector("textarea")?.value);
  }));
  function finish(decision, feedback) {
    vscode.postMessage({ type: "approval", requestId: r.requestId, decision, feedback });
    c.querySelectorAll("button,textarea").forEach(x => x.disabled = true);
    c.querySelector("h4").textContent = decision === "deny" ? "Denied" : decision === "always" ? "Allowed for this session" : "Allowed";
    c.style.opacity = ".6";
  }
  add(c);
}

function plan(r) {
  const c = div("card plan", "<h4>Ready to code? Here is the plan</h4>" + md(r.plan) +
    '<div class="row"><button data-m="accept-edits">Yes, auto-accept edits</button><button data-m="default" class="secondary">Yes, ask before edits</button><button data-m="" class="secondary">Keep planning</button></div>');
  c.querySelectorAll("button").forEach(b => b.addEventListener("click", () => {
    vscode.postMessage({ type: "plan", requestId: r.requestId, mode: b.dataset.m || null });
    c.querySelectorAll("button").forEach(x => x.disabled = true); c.style.opacity = ".6";
  }));
  add(c);
}

function confirmCard(r) {
  const c = div("card", "<div>" + esc(r.question) + '</div><div class="row"><button data-y="1">Yes</button><button data-y="" class="secondary">No</button></div>');
  c.querySelectorAll("button").forEach(b => b.addEventListener("click", () => {
    vscode.postMessage({ type: "confirm", requestId: r.requestId, yes: !!b.dataset.y });
    c.querySelectorAll("button").forEach(x => x.disabled = true); c.style.opacity = ".6";
  }));
  add(c);
}

window.addEventListener("message", ({ data: m }) => {
  switch (m.type) {
    case "event": onEvent(m.event); break;
    case "user": add(div("msg user", esc(m.text))); log.scrollTop = log.scrollHeight; break;
    case "output": add(div("msg notice", esc(m.text))); break;
    case "approval": approval(m.req); break;
    case "plan": plan(m.req); break;
    case "confirm": confirmCard(m.req); break;
    case "notice": case "status": add(div("msg notice", esc(m.text))); break;
    case "error": add(div("msg error", esc(m.text))); break;
    case "clear": log.innerHTML = ""; break;
    case "session": add(div("msg notice", "✦ Venus Code · " + esc(m.info.model) + " · " + esc(m.info.permissionMode) + " · sandbox " + esc(m.info.sandbox))); break;
    case "stats": {
      const s = m.stats; const cost = (s.costIsLowerBound ? "≥" : "") + "$" + (s.costUsd || 0).toFixed(3);
      stats.textContent = cost + (s.contextFraction != null ? " · ctx " + Math.round(s.contextFraction * 100) + "%" : "") + (s.focus && s.focus !== "main" ? " · → " + s.focus : "");
      break;
    }
  }
});

function submit() {
  const t = input.value.trim();
  if (!t) { if (running) vscode.postMessage({ type: "interrupt" }); return; }
  vscode.postMessage({ type: "send", text: t }); input.value = ""; input.style.height = "";
}
input.addEventListener("keydown", e => { if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); submit(); } if (e.key === "Escape" && running) vscode.postMessage({ type: "interrupt" }); });
input.addEventListener("input", () => { input.style.height = "auto"; input.style.height = Math.min(input.scrollHeight, 200) + "px"; });
go.addEventListener("click", () => { if (running && !input.value.trim()) vscode.postMessage({ type: "interrupt" }); else submit(); });
log.addEventListener("click", e => { const a = e.target.closest && e.target.closest("a"); if (a) { /* links open in the browser via VS Code */ } });
vscode.postMessage({ type: "ready" });
</script>
</body>
</html>`;
}
