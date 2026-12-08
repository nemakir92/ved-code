// Venus chat panel. Everything from the agent is HTML-escaped before formatting.
/* eslint-disable no-undef */
(function () {
  "use strict";
  const vscode = acquireVsCodeApi();
  const $ = (id) => document.getElementById(id);
  const log = $("log"), input = $("input"), send = $("send"), popup = $("popup");
  const modeBtn = $("mode"), modelBtn = $("model"), effortBtn = $("effort"), ctxBox = $("ctx"), ctxBtn = $("ctxToggle");
  const thinking = $("thinking"), verbEl = $("verb"), elapsedEl = $("elapsed"), stats = $("stats");

  const MODES = [
    { id: "default", label: "⏸ Ask before edits" },
    { id: "accept-edits", label: "⏵⏵ Edit automatically" },
    { id: "plan", label: "◇ Plan mode" },
  ];
  const VERBS = ["Thinking", "Pondering", "Reading", "Tinkering", "Orbiting", "Working", "Weighing it up", "Connecting dots", "Sketching", "Untangling"];

  let mode = "default", running = false, runStart = 0, tokens = 0, verbTimer = null;
  const streaming = {};   // agent -> {el, text}
  const thoughts = {};    // agent -> {el, text, start} while the model is thinking
  const tools = {};       // tool id -> {el, name}
  const cards = {};       // requestId -> card element
  let popupState = null;  // {kind, items, sel, start}
  let commands = null;

  // ───────── formatting ─────────
  function esc(s) {
    return String(s == null ? "" : s).replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]));
  }
  function inline(s) {
    return s
      .replace(/`([^`]+)`/g, "<code>$1</code>")
      .replace(/\*\*([^*]+)\*\*/g, "<b>$1</b>")
      .replace(/(^|[^*\w])\*([^*\n]+)\*/g, "$1<i>$2</i>")
      .replace(/\[([^\]]+)\]\((https?:\/\/[^)\s]+)\)/g, '<a href="$2">$1</a>');
  }
  // Minimal markdown: fenced code, lists, headings, tables, paragraphs. Input is escaped first.
  function md(src) {
    const blocks = [];
    let s = esc(src).replace(/```([\w+-]*)\n([\s\S]*?)(```|$)/g, (_, lang, code) => {
      blocks.push("<pre><code>" + code.replace(/\n$/, "") + "</code></pre>");
      return "\n\u0000" + (blocks.length - 1) + "\u0000\n";
    });
    const out = [];
    let para = [], list = null, table = null;
    const flushPara = () => { if (para.length) { out.push("<p>" + para.map(inline).join("<br>") + "</p>"); para = []; } };
    const flushList = () => { if (list) { out.push("</" + list + ">"); list = null; } };
    const flushTable = () => { if (table) { out.push("<table>" + table.join("") + "</table>"); table = null; } };
    for (const line of s.split("\n")) {
      const blk = line.match(/^\u0000(\d+)\u0000$/);
      if (blk) { flushPara(); flushList(); flushTable(); out.push(blocks[+blk[1]]); continue; }
      if (/^\s*\|.*\|\s*$/.test(line)) {
        flushPara(); flushList();
        if (/^\s*\|[\s:|-]+\|\s*$/.test(line)) continue;
        table = table || [];
        const tag = table.length === 0 ? "th" : "td";
        table.push("<tr>" + line.trim().slice(1, -1).split("|").map((c) => "<" + tag + ">" + inline(c.trim()) + "</" + tag + ">").join("") + "</tr>");
        continue;
      }
      flushTable();
      const li = line.match(/^\s*([-*]|\d+\.)\s+(.*)/);
      if (li) {
        flushPara();
        const kind = /\d/.test(li[1]) ? "ol" : "ul";
        if (list !== kind) { flushList(); out.push("<" + kind + ">"); list = kind; }
        out.push("<li>" + inline(li[2]) + "</li>");
        continue;
      }
      flushList();
      const h = line.match(/^(#{1,4})\s+(.*)/);
      if (h) { flushPara(); out.push("<h" + h[1].length + ">" + inline(h[2]) + "</h" + h[1].length + ">"); continue; }
      if (!line.trim()) { flushPara(); continue; }
      para.push(line);
    }
    flushPara(); flushList(); flushTable();
    return out.join("");
  }
  function diffHtml(d) {
    return esc(d).split("\n").map((l) =>
      l.startsWith("@@") ? '<span class="hunk">' + l + "</span>"
        : l.startsWith("+++") || l.startsWith("---") ? '<span class="hunk">' + l + "</span>"
        : l.startsWith("+") ? '<span class="add">' + l + "</span>"
        : l.startsWith("-") ? '<span class="del">' + l + "</span>"
        : "<span>" + l + "</span>"
    ).join("");
  }
  window.md = md; window.esc = esc; // for tests

  // ───────── transcript helpers ─────────
  function nearBottom() { return log.scrollHeight - log.scrollTop - log.clientHeight < 120; }
  function add(el) {
    const empty = $("empty");
    if (empty) empty.remove();
    const stick = nearBottom();
    log.appendChild(el);
    if (stick) log.scrollTop = log.scrollHeight;
    return el;
  }
  function el(tag, cls, html) { const e = document.createElement(tag); if (cls) e.className = cls; if (html != null) e.innerHTML = html; return e; }
  function who(agent) { return agent && agent !== "main" ? '<span class="who">' + esc(agent) + "</span>" : ""; }
  const TOOL_LABEL = { Write: "Write", Edit: "Update", ApplyPatch: "Patch", Bash: "Bash", Read: "Read", Glob: "Search", Grep: "Search", WebFetch: "Fetch", WebSearch: "Web search", Task: "Task", Lsp: "Lsp", Symbols: "Symbols", Check: "Check", Diagnostics: "Diagnostics" };
  function argOf(name, i) {
    if (!i) return "";
    const pick = (k) => (typeof i[k] === "string" ? i[k] : null);
    if (name === "ApplyPatch") {
      const files = (i.patch || "").split("\n").map((l) => (l.match(/^\*\*\* (?:Update|Add|Delete) File: (.*)/) || l.match(/^\+\+\+ b\/(.*)/) || [])[1]).filter(Boolean);
      return files.join(", ") || "patch";
    }
    if (name === "Lsp") return [pick("operation"), pick("file_path"), pick("symbol")].filter(Boolean).join(" ");
    if (name === "Diagnostics") return (i.files || []).join(", ");
    if (name === "Browser") return i.action === "navigate" ? i.url : i.action + (i.ref ? " [" + i.ref + "]" : "") + (i.key ? " " + i.key : "");
    return pick("file_path") || pick("command") || pick("pattern") || pick("query") || pick("url") || pick("description") || pick("name") || "";
  }
  function summary(name, out, isErr) {
    const lines = out ? out.replace(/\s+$/, "").split("\n") : [];
    if (isErr) {
      const code = (out || "").match(/\[exit code (\d+)\]\s*$/);
      const last = lines.filter((l) => l.trim() && !/^\[exit code/.test(l)).pop() || "failed";
      return (code ? "exit " + code[1] + " · " : "") + last.slice(0, 140);
    }
    if (name === "Read") return "Read " + lines.length + " line" + (lines.length === 1 ? "" : "s");
    if (name === "Edit" || name === "Write" || name === "ApplyPatch") {
      const add = lines.filter((l) => l.startsWith("+") && !l.startsWith("+++")).length;
      const del = lines.filter((l) => l.startsWith("-") && !l.startsWith("---")).length;
      return lines[0].replace(/^(Edited|Updated|Created|Applied patch)\s*/, "$1 ").slice(0, 120) + (add || del ? "  (+" + add + " −" + del + ")" : "");
    }
    if (name === "Glob" || name === "Grep" || name === "Symbols") return lines.length + " result" + (lines.length === 1 ? "" : "s");
    if (name === "Browser") {
      const t = (out.match(/^title: (.*)$/m) || [])[1];
      return t ? "“" + t + "”" : lines[0].slice(0, 140);
    }
    if (!lines.length) return "(no output)";
    return lines[0].slice(0, 140) + (lines.length > 1 ? "  … +" + (lines.length - 1) + " lines" : "");
  }

  // ───────── thinking ─────────
  // A thought streams in live (latest lines visible), then collapses to "Thought for Ns";
  // clicking the header shows all of it.
  function thoughtEl(agent, text, live) {
    const d = el("div", "thought" + (live ? " live" : ""),
      '<div class="head">' + who(agent) + '<span class="label">' + (live ? "Thinking…" : "Thought") + '</span><span class="chev">›</span></div><div class="body"></div>');
    d.querySelector(".body").textContent = text;
    d.querySelector(".head").addEventListener("click", () => d.classList.toggle("open"));
    return d;
  }
  function endThought(agent, finalText) {
    const t = thoughts[agent];
    if (!t) return false;
    delete thoughts[agent];
    if (finalText != null) { t.text = finalText; t.el.querySelector(".body").textContent = finalText; }
    t.el.classList.remove("live");
    const secs = Math.round((Date.now() - t.start) / 1000);
    t.el.querySelector(".label").textContent = secs >= 1 ? "Thought for " + secs + "s" : "Thought";
    if (!t.text.trim()) t.el.remove();
    return true;
  }

  // ───────── agent events ─────────
  function onEvent(e) {
    switch (e.type) {
      case "thinking_delta": {
        let t = thoughts[e.agent];
        if (!t) t = thoughts[e.agent] = { el: add(thoughtEl(e.agent, "", true)), text: "", start: Date.now() };
        t.text += e.text;
        const body = t.el.querySelector(".body");
        const stick = nearBottom();
        body.textContent = t.text;
        body.scrollTop = body.scrollHeight;
        if (stick) log.scrollTop = log.scrollHeight;
        break;
      }
      case "thinking": {
        // Final text: completes the streamed block, or adds one when nothing streamed.
        if (endThought(e.agent, e.text)) break;
        const done = thoughtEl(e.agent, e.text, false);
        const s = streaming[e.agent];
        if (s && s.el.parentNode) s.el.parentNode.insertBefore(done, s.el); else add(done);
        break;
      }
      case "text_delta": {
        if (thoughts[e.agent]) endThought(e.agent);
        let s = streaming[e.agent];
        if (!s) {
          s = streaming[e.agent] = { el: add(el("div", "turn assistant streaming", who(e.agent) + '<div class="md"></div>')), text: "" };
        }
        s.text += e.text;
        const stick = nearBottom();
        s.el.querySelector(".md").innerHTML = md(s.text);
        if (stick) log.scrollTop = log.scrollHeight;
        break;
      }
      case "stream_reset": {
        const s = streaming[e.agent]; if (s) { s.text = ""; s.el.querySelector(".md").innerHTML = ""; }
        const t = thoughts[e.agent]; if (t) { t.text = ""; t.el.querySelector(".body").textContent = ""; }
        break;
      }
      case "assistant_text": {
        const s = streaming[e.agent];
        delete streaming[e.agent];
        if (s) { s.el.classList.remove("streaming"); s.el.querySelector(".md").innerHTML = md(e.text); }
        else add(el("div", "turn assistant", who(e.agent) + '<div class="md">' + md(e.text) + "</div>"));
        break;
      }
      case "tool_start": {
        endThought(e.agent);
        const s = streaming[e.agent];
        if (s) { s.el.classList.remove("streaming"); delete streaming[e.agent]; }
        if (e.name === "TodoWrite") {
          const items = (e.input.todos || []).map((t) =>
            '<div class="t ' + (t.status === "completed" ? "done" : t.status === "in_progress" ? "doing" : "") + '">' +
            (t.status === "completed" ? "☒" : t.status === "in_progress" ? "◐" : "☐") + " <span>" + esc(t.content) + "</span></div>").join("");
          add(el("div", "todos", items));
          break;
        }
        const arg = argOf(e.name, e.input);
        const isFile = !!(e.input && e.input.file_path);
        const d = el("div", "tool running",
          '<div class="head">' + who(e.agent) + '<span class="name">' + esc(TOOL_LABEL[e.name] || e.name) + '</span>' +
          '<span class="arg' + (isFile ? " link" : "") + '" title="' + esc(arg) + '">' + esc(arg) + "</span></div>");
        if (isFile) d.querySelector(".arg").addEventListener("click", (ev) => { ev.stopPropagation(); vscode.postMessage({ type: "openFile", path: e.input.file_path }); });
        tools[e.id] = { el: add(d), name: e.name };
        break;
      }
      case "tool_end": {
        const t = tools[e.id];
        if (!t) break;
        const d = t.el;
        d.classList.remove("running");
        d.classList.add(e.is_error ? "err" : "ok");
        const isDiff = ["Edit", "Write", "ApplyPatch"].includes(e.name) && !e.is_error;
        d.appendChild(el("div", "res", esc(summary(e.name, e.output, e.is_error))));
        const pre = el("pre", "out" + (isDiff ? " diff" : ""), isDiff ? diffHtml(e.output.split("\n").slice(1).join("\n")) : esc(e.output));
        const showNow = isDiff || e.is_error || e.name === "Diagnostics";
        pre.hidden = !showNow;
        d.appendChild(pre);
        d.querySelector(".head").addEventListener("click", () => (pre.hidden = !pre.hidden));
        break;
      }
      case "permission_denied": add(el("div", "error", who(e.agent) + "✗ " + esc(e.tool) + ": " + esc(e.reason))); break;
      case "team_message":
        if (e.from !== "user") add(el("div", "mail", '<span class="from">' + esc(e.from) + "</span> → " + esc(e.to) + '<div class="md">' + md(e.text) + "</div>"));
        break;
      case "notice": add(el("div", "notice", esc(e.message))); break;
      case "compacted": add(el("div", "notice", "⟳ Context compacted: ~" + e.before_tokens + " → ~" + e.after_tokens + " tokens")); break;
      case "usage": tokens += (e.usage.output_tokens || 0); break;
      case "agent_status": if (e.agent === "main") setRunning(e.status === "running"); break;
    }
  }

  function setRunning(on) {
    if (on === running) return;
    running = on;
    send.classList.toggle("stop", on);
    send.textContent = on ? "■" : "↑";
    send.title = on ? "Stop (Esc)" : "Send (Enter)";
    updateSend();
    thinking.hidden = !on;
    clearInterval(verbTimer);
    if (on) {
      runStart = Date.now(); tokens = 0;
      let i = Math.floor(Math.random() * VERBS.length);
      verbEl.textContent = VERBS[i];
      verbTimer = setInterval(() => {
        const secs = Math.round((Date.now() - runStart) / 1000);
        elapsedEl.textContent = "(" + secs + "s" + (tokens ? " · ↓ " + (tokens > 999 ? (tokens / 1000).toFixed(1) + "k" : tokens) + " tokens" : "") + ")";
        if (secs % 4 === 0) verbEl.textContent = VERBS[(i++) % VERBS.length];
      }, 1000);
    }
  }

  // ───────── cards ─────────
  function approval(r) {
    const c = el("div", "card ask");
    const verb = { Edit: "Edit file", Write: (r.files && r.files[0] && r.files[0].original == null) ? "Create file" : "Write file", ApplyPatch: "Apply patch", Bash: "Run command" }[r.tool] || "Use " + r.tool;
    const preview = r.preview ? '<pre class="diff">' + diffHtml(r.preview.length > 12000 ? r.preview.slice(0, 12000) + "\n…" : r.preview) + "</pre>" : "";
    const body = r.tool === "Bash" ? '<pre class="diff"><span>' + esc(r.summary) + "</span></pre>" : preview;
    c.innerHTML =
      "<h3>" + who(r.agent) + esc(verb) + "</h3>" +
      '<div class="sub">' + esc(r.tool === "Bash" ? r.reason : r.summary) + "</div>" + body +
      (r.files && r.files.length ? '<div class="row"><button class="link" data-a="diff">Open side-by-side diff ↗</button></div>' : "") +
      '<div class="opts">' +
      '<button class="opt sel" data-d="once"><span class="n">1</span>Yes</button>' +
      '<button class="opt" data-d="always"><span class="n">2</span>Yes, and don’t ask again for <code>' + esc(r.rule) + "</code> this session</button>" +
      '<button class="opt" data-d="deny"><span class="n">3</span>No, and tell Venus what to do differently</button></div>';
    c.dataset.req = r.requestId;
    cards[r.requestId] = c;
    c.querySelectorAll("[data-d]").forEach((b) => b.addEventListener("click", () => choose(r.requestId, b.dataset.d)));
    const dl = c.querySelector("[data-a=diff]");
    if (dl) dl.addEventListener("click", () => vscode.postMessage({ type: "openDiff", requestId: r.requestId, files: r.files }));
    add(c);
    c.scrollIntoView({ block: "nearest" });
  }
  function choose(req, d) {
    const c = cards[req];
    if (!c || c.classList.contains("done")) return;
    if (d === "deny" && !c.querySelector("textarea")) {
      const t = el("textarea");
      t.rows = 2;
      t.placeholder = "Tell Venus what to do instead (Enter to send, empty to just stop)";
      c.appendChild(t);
      t.focus();
      t.addEventListener("keydown", (ev) => { if (ev.key === "Enter" && !ev.shiftKey) { ev.preventDefault(); finish(req, "deny", t.value); } if (ev.key === "Escape") finish(req, "deny", ""); });
      return;
    }
    finish(req, d, c.querySelector("textarea") ? c.querySelector("textarea").value : undefined);
  }
  function finish(req, decision, feedback) {
    vscode.postMessage({ type: "approval", requestId: req, decision, feedback });
    markDone(req, decision);
  }
  function markDone(req, decision) {
    const c = cards[req];
    if (!c || c.classList.contains("done")) return;
    c.classList.add("done");
    c.querySelectorAll("button,textarea").forEach((x) => (x.disabled = true));
    const h = c.querySelector("h3");
    h.innerHTML += ' <span class="dim">— ' + (decision === "deny" ? "declined" : decision === "always" ? "allowed for this session" : "allowed") + "</span>";
    delete cards[req];
    input.focus();
  }
  function plan(r) {
    const c = el("div", "card ask",
      "<h3>Ready to code?</h3><div class=\"sub\">Here is Venus’s plan:</div><div class=\"md\">" + md(r.plan) + "</div>" +
      '<div class="opts"><button class="opt sel" data-m="accept-edits"><span class="n">1</span>Yes, and edit automatically</button>' +
      '<button class="opt" data-m="default"><span class="n">2</span>Yes, and ask before each edit</button>' +
      '<button class="opt" data-m=""><span class="n">3</span>No, keep planning</button></div>');
    cards[r.requestId] = c;
    c.querySelectorAll("[data-m]").forEach((b) => b.addEventListener("click", () => {
      vscode.postMessage({ type: "plan", requestId: r.requestId, mode: b.dataset.m || null });
      if (b.dataset.m) setMode(b.dataset.m, false);
      markDone(r.requestId, b.dataset.m ? "once" : "deny");
    }));
    add(c);
  }
  function confirmCard(r) {
    const c = el("div", "card ask", "<h3>" + esc(r.question) + '</h3><div class="opts"><button class="opt sel" data-y="1"><span class="n">1</span>Yes</button><button class="opt" data-y=""><span class="n">2</span>No</button></div>');
    cards[r.requestId] = c;
    c.querySelectorAll("[data-y]").forEach((b) => b.addEventListener("click", () => {
      vscode.postMessage({ type: "confirm", requestId: r.requestId, yes: !!b.dataset.y });
      markDone(r.requestId, b.dataset.y ? "once" : "deny");
    }));
    add(c);
  }
  // The newest open card answers 1/2/3 when the input is empty.
  function openCard() { const ks = Object.keys(cards); return ks.length ? cards[ks[ks.length - 1]] : null; }

  // ───────── sign-in ─────────
  const PROVIDERS = [
    { id: "anthropic", label: "Anthropic (Claude)", url: "https://console.anthropic.com/settings/keys", models: ["anthropic/claude-sonnet-5-5", "anthropic/claude-opus-5-5", "anthropic/claude-haiku-5-5"] },
    { id: "openai", label: "OpenAI (GPT)", url: "https://platform.openai.com/api-keys", models: ["openai/gpt-5.5", "openai/gpt-5.4"] },
    { id: "openrouter", label: "OpenRouter", url: "https://openrouter.ai/settings/keys", models: ["openrouter/anthropic/claude-sonnet-5-5", "openrouter/openai/gpt-5.5"] },
    { id: "ollama", label: "Ollama (local, no key)", url: "", models: ["ollama/qwen2.5-coder:14b", "ollama/qwen2.5-coder:32b"] },
  ];
  function signin(provider, message) {
    if (document.querySelector(".card.signin")) return;
    const c = el("div", "card signin");
    c.innerHTML =
      "<h3>Connect a model</h3>" +
      '<div class="sub">' + esc(message || "Venus needs an API key to talk to a model.") + " Keys are stored in your OS keychain (or a file only you can read), never in settings.</div>" +
      "<label>Provider</label><select id=\"sp\">" + PROVIDERS.map((p) => '<option value="' + p.id + '"' + (p.id === provider ? " selected" : "") + ">" + esc(p.label) + "</option>").join("") + "</select>" +
      '<label id="kl">API key <button class="link" id="getkey">Get a key ↗</button></label><input id="sk" type="password" placeholder="Paste your key" autocomplete="off">' +
      "<label>Model</label><select id=\"sm\"></select>" +
      '<div class="row"><button class="btn" id="sgo">Connect</button><span class="dim" id="smsg"></span></div>';
    add(c);
    const sp = c.querySelector("#sp"), sm = c.querySelector("#sm"), sk = c.querySelector("#sk"), kl = c.querySelector("#kl"), msg = c.querySelector("#smsg");
    const fill = () => {
      const p = PROVIDERS.find((x) => x.id === sp.value);
      sm.innerHTML = p.models.map((m) => '<option value="' + m + '">' + esc(m) + "</option>").join("");
      const local = p.id === "ollama";
      sk.hidden = local; kl.hidden = local;
    };
    sp.addEventListener("change", fill);
    fill();
    c.querySelector("#getkey").addEventListener("click", () => { const p = PROVIDERS.find((x) => x.id === sp.value); if (p.url) vscode.postMessage({ type: "openUrl", url: p.url }); });
    c.querySelector("#sgo").addEventListener("click", () => {
      msg.textContent = "Checking…";
      vscode.postMessage({ type: "signin", provider: sp.value, key: sk.value.trim(), model: sm.value });
    });
    sk.addEventListener("keydown", (ev) => { if (ev.key === "Enter") c.querySelector("#sgo").click(); });
    setTimeout(() => sk.focus(), 50);
  }

  // ───────── composer ─────────
  function updateSend() { send.disabled = !running && !input.value.trim(); }
  function autosize() { input.style.height = "auto"; input.style.height = Math.min(input.scrollHeight, 240) + "px"; updateSend(); }
  function submit() {
    const t = input.value.trim();
    if (!t) { if (running) vscode.postMessage({ type: "interrupt" }); return; }
    hidePopup();
    vscode.postMessage({ type: "send", text: t });
    input.value = "";
    autosize();
  }
  function setMode(m, notify) {
    mode = m;
    const info = MODES.find((x) => x.id === m) || MODES[0];
    modeBtn.textContent = info.label;
    modeBtn.className = "pill mode-" + m;
    if (notify !== false) vscode.postMessage({ type: "setMode", mode: m });
  }
  function cycleMode() { const i = MODES.findIndex((x) => x.id === mode); setMode(MODES[(i + 1) % MODES.length].id); }

  // popups: "/" commands at the start, "@" file mentions anywhere
  function tokenAtCursor() {
    const v = input.value, pos = input.selectionStart;
    const before = v.slice(0, pos);
    const m = before.match(/(^|\s)([@/])([^\s@]*)$/);
    if (!m) return null;
    if (m[2] === "/" && before.trim() !== m[2] + m[3]) return null; // commands only at the start
    return { kind: m[2] === "/" ? "cmd" : "file", query: m[3], start: pos - m[3].length - 1 };
  }
  function refreshPopup() {
    const t = tokenAtCursor();
    if (!t) return hidePopup();
    if (t.kind === "cmd") {
      if (!commands) { vscode.postMessage({ type: "commands" }); return; }
      const items = commands.filter((c) => c.name.startsWith(t.query)).slice(0, 30).map((c) => ({ key: "/" + c.name, desc: c.description, insert: "/" + c.name + (c.args ? " " : "") }));
      showPopup(t, items);
    } else {
      vscode.postMessage({ type: "files", query: t.query });
      popupState = Object.assign(popupState || { items: [], sel: 0 }, { kind: "file", start: t.start, pending: t.query });
    }
  }
  function showPopup(t, items) {
    if (!items.length) return hidePopup();
    popupState = { kind: t.kind, items, sel: 0, start: t.start };
    renderPopup();
  }
  function renderPopup() {
    const st = popupState;
    popup.innerHTML = "";
    st.items.forEach((it, i) => {
      const d = el("div", "item" + (i === st.sel ? " sel" : ""), '<span class="k">' + esc(it.key) + '</span><span class="d">' + esc(it.desc || "") + "</span>");
      d.addEventListener("mousedown", (ev) => { ev.preventDefault(); st.sel = i; acceptPopup(); });
      popup.appendChild(d);
    });
    popup.hidden = false;
    const s = popup.children[st.sel];
    if (s) s.scrollIntoView({ block: "nearest" });
  }
  function hidePopup() { popup.hidden = true; popupState = null; }
  function acceptPopup() {
    const st = popupState;
    if (!st || !st.items.length) return false;
    const it = st.items[st.sel];
    const v = input.value, pos = input.selectionStart;
    input.value = v.slice(0, st.start) + it.insert + v.slice(pos);
    const np = st.start + it.insert.length;
    input.setSelectionRange(np, np);
    hidePopup();
    autosize();
    input.focus();
    return true;
  }

  input.addEventListener("keydown", (e) => {
    if (popupState && !popup.hidden) {
      if (e.key === "ArrowDown") { e.preventDefault(); popupState.sel = (popupState.sel + 1) % popupState.items.length; return renderPopup(); }
      if (e.key === "ArrowUp") { e.preventDefault(); popupState.sel = (popupState.sel - 1 + popupState.items.length) % popupState.items.length; return renderPopup(); }
      if (e.key === "Tab" || (e.key === "Enter" && !e.shiftKey)) { if (acceptPopup()) { e.preventDefault(); return; } }
      if (e.key === "Escape") { e.preventDefault(); return hidePopup(); }
    }
    if (e.key === "Tab" && e.shiftKey) { e.preventDefault(); return cycleMode(); }
    const card = openCard();
    if (card && !input.value && /^[123]$/.test(e.key)) {
      const opts = card.querySelectorAll(".opt");
      const b = opts[+e.key - 1];
      if (b) { e.preventDefault(); b.click(); }
      return;
    }
    if (e.key === "Enter" && !e.shiftKey) { e.preventDefault(); return submit(); }
    if (e.key === "Escape" && running) { e.preventDefault(); vscode.postMessage({ type: "interrupt" }); }
  });
  input.addEventListener("input", () => { autosize(); refreshPopup(); });
  input.addEventListener("click", refreshPopup);
  input.addEventListener("blur", () => setTimeout(hidePopup, 150));
  input.addEventListener("paste", (e) => {
    const items = (e.clipboardData && e.clipboardData.items) || [];
    for (const it of items) {
      if (it.kind === "file" && /^image\//.test(it.type)) {
        e.preventDefault();
        const f = it.getAsFile();
        const r = new FileReader();
        r.onload = () => vscode.postMessage({ type: "image", mime: it.type, data: String(r.result).split(",")[1] });
        r.readAsDataURL(f);
      }
    }
  });
  send.addEventListener("click", () => (running && !input.value.trim() ? vscode.postMessage({ type: "interrupt" }) : submit()));
  modeBtn.addEventListener("click", cycleMode);
  modelBtn.addEventListener("click", () => vscode.postMessage({ type: "pickModel" }));
  effortBtn.addEventListener("click", () => vscode.postMessage({ type: "pickEffort" }));
  $("at").addEventListener("click", () => {
    const pos = input.selectionStart, v = input.value;
    const pre = pos > 0 && !/\s$/.test(v.slice(0, pos)) ? " @" : "@";
    input.value = v.slice(0, pos) + pre + v.slice(pos);
    input.setSelectionRange(pos + pre.length, pos + pre.length);
    input.focus();
    refreshPopup();
  });
  ctxBtn.addEventListener("click", () => vscode.postMessage({ type: "toggleContext" }));
  document.querySelectorAll(".ex").forEach((b) => b.addEventListener("click", () => { input.value = b.textContent; autosize(); submit(); }));
  log.addEventListener("click", (e) => {
    const a = e.target.closest && e.target.closest("a[href]");
    if (a) { e.preventDefault(); vscode.postMessage({ type: "openUrl", url: a.getAttribute("href") }); }
  });
  window.addEventListener("keydown", (e) => { if (e.key === "Escape" && running && document.activeElement !== input) vscode.postMessage({ type: "interrupt" }); });

  // ───────── history replay ─────────
  function replay(messages) {
    for (const m of messages) {
      for (const b of m.content) {
        if (b.type === "text" && m.role === "user") {
          const t = b.text.replace(/\n*<ide_context>[\s\S]*<\/ide_context>\s*$/, "");
          if (t.trim() && !t.startsWith("<")) add(el("div", "turn user", esc(t)));
        } else if (b.type === "text") onEvent({ type: "assistant_text", agent: "main", text: b.text });
        else if (b.type === "thinking" && b.text && b.text.trim()) add(thoughtEl("main", b.text, false));
        else if (b.type === "tool_use") onEvent({ type: "tool_start", agent: "main", id: b.id, name: b.name, input: b.input });
        else if (b.type === "tool_result") onEvent({ type: "tool_end", id: b.toolUseId, name: (tools[b.toolUseId] || {}).name, output: b.content, is_error: b.isError });
      }
    }
  }

  // ───────── messages from the extension ─────────
  window.addEventListener("message", ({ data: m }) => {
    switch (m.type) {
      case "event": onEvent(m.event); break;
      case "user": add(el("div", "turn user", esc(m.text))); log.scrollTop = log.scrollHeight; break;
      case "output": add(el("div", "notice", esc(m.text))); break;
      case "approval": approval(m.req); break;
      case "approvalDone": markDone(m.requestId, m.decision); break;
      case "plan": plan(m.req); break;
      case "confirm": confirmCard(m.req); break;
      case "notice": add(el("div", "notice", esc(m.text))); break;
      case "error": add(el("div", "error", esc(m.text))); break;
      case "stopped": setRunning(false); add(el("div", "error", "Venus stopped: " + esc(m.text) + "\nSend a message to start again.")); break;
      case "starting": stats.textContent = "Starting…"; break;
      case "clear":
        log.innerHTML = "";
        for (const k of Object.keys(streaming)) delete streaming[k];
        for (const k of Object.keys(thoughts)) delete thoughts[k];
        setRunning(false);
        break;
      case "history": replay(m.messages); break;
      case "session":
        setMode(m.mode || m.info.permissionMode || "default", false);
        modelBtn.textContent = m.info.model;
        stats.textContent = "sandbox " + m.info.sandbox;
        { const s = document.querySelector(".card.signin"); if (s) s.remove(); }
        break;
      case "mode": setMode(m.mode, false); break;
      case "model": modelBtn.textContent = m.model; break;
      case "reasoning": setEffortLabel(m.reasoning); break;
      case "signin": signin(m.provider, m.message); stats.textContent = ""; break;
      case "signinError": { const x = document.querySelector("#smsg"); if (x) x.textContent = m.text; break; }
      case "signedIn": { const s = document.querySelector(".card.signin"); if (s) s.remove(); break; }
      case "trustPrompt": {
        const c = el("div", "card ask", "<h3>Trust this project’s settings?</h3><div class=\"sub\">This folder has <code>.venus/settings.json</code> that can run hooks, start MCP servers, add checks and allow-rules. It is ignored until you trust it.</div>" +
          '<div class="row"><button class="btn" data-t="trust">Trust and restart</button><button class="btn ghost" data-t="review">Review settings</button></div>');
        c.querySelector("[data-t=trust]").addEventListener("click", () => vscode.postMessage({ type: "trust" }));
        c.querySelector("[data-t=review]").addEventListener("click", () => vscode.postMessage({ type: "reviewSettings" }));
        add(c);
        break;
      }
      case "context": {
        if (!m.file) { ctxBox.hidden = true; break; }
        ctxBox.hidden = false;
        ctxBtn.textContent = "⧉ " + m.file + (m.selection ? ":" + m.selection.start + (m.selection.end !== m.selection.start ? "-" + m.selection.end : "") : "");
        ctxBtn.classList.toggle("off", !m.include);
        ctxBtn.title = m.include ? "Venus sees this file" + (m.selection ? " and selection" : "") + " (click to stop sharing)" : "Not shared (click to share)";
        break;
      }
      case "files": {
        const t = tokenAtCursor();
        if (!t || t.kind !== "file" || t.query !== m.query) break;
        showPopup(t, m.items.map((f) => ({ key: f.split("/").pop(), desc: f, insert: "@" + f + " " })));
        break;
      }
      case "commands": commands = m.items; refreshPopup(); break;
      case "insert": {
        const pos = input.selectionStart, v = input.value;
        input.value = v.slice(0, pos) + m.text + v.slice(pos);
        autosize(); input.focus();
        break;
      }
      case "focusInput": input.focus(); break;
      case "requestInterrupt": vscode.postMessage({ type: "interrupt" }); break;
      case "stats": {
        const s = m.stats;
        const cost = (s.costIsLowerBound ? "≥" : "") + "$" + (s.costUsd || 0).toFixed(3);
        stats.textContent = cost + (s.contextFraction != null ? " · " + Math.round(s.contextFraction * 100) + "% context" : "") + (s.focus && s.focus !== "main" ? " · talking to " + s.focus : "");
        break;
      }
    }
  });

  function setEffortLabel(r) {
    if (!r) return;
    const off = r.thinking === "off" || r.effort === "none";
    effortBtn.textContent = off ? "◌ no thinking" : r.effort ? "✻ " + r.effort : "✻ auto";
    effortBtn.title = "Reasoning: " + (r.label || "") + (r.show === false ? " (thinking hidden)" : "") + " — click to change. Say \"ultrathink\" in a prompt for max effort on that request.";
    effortBtn.classList.toggle("on", !!r.effort && !off);
  }

  window.onAgentEvent = onEvent; // for tests

  setMode("default", false);
  modelBtn.textContent = "model";
  effortBtn.textContent = "✻ auto";
  autosize();
  vscode.postMessage({ type: "ready" });
  input.focus();
})();
