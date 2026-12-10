// V-max Ops page. Every value from the server is inserted as text (never as HTML).
(function () {
  "use strict";

  // ── token: from the link's #token=…, kept for this tab only, then removed from the address bar
  const m = location.hash.match(/token=([A-Za-z0-9_-]+)/);
  if (m) {
    try { sessionStorage.setItem("vmax-ops-token", m[1]); } catch (e) { /* storage blocked */ }
    window.__vmaxToken = m[1];
    history.replaceState(null, "", location.pathname);
  }
  function token() {
    if (window.__vmaxToken) return window.__vmaxToken;
    try { return sessionStorage.getItem("vmax-ops-token") || ""; } catch (e) { return ""; }
  }

  // ── tiny DOM helpers
  const $ = (id) => document.getElementById(id);
  function h(tag, attrs, ...kids) {
    const e = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v == null || v === false) continue;
      if (k === "class") e.className = v;
      else if (k === "style") e.style.cssText = v;
      else e.setAttribute(k, v === true ? "" : v);
    }
    for (const k of kids.flat()) if (k != null && k !== false) e.append(k instanceof Node ? k : document.createTextNode(String(k)));
    return e;
  }
  const NS = "http://www.w3.org/2000/svg";
  function s(tag, attrs, ...kids) {
    const e = document.createElementNS(NS, tag);
    for (const [k, v] of Object.entries(attrs || {})) if (v != null) e.setAttribute(k, v);
    for (const k of kids.flat()) if (k != null) e.append(k instanceof Node ? k : document.createTextNode(String(k)));
    return e;
  }
  function put(id, ...kids) { const e = $(id); e.replaceChildren(...kids.flat().filter((k) => k != null)); return e; }

  // ── formatting
  const nf = new Intl.NumberFormat(undefined);
  function money(v, exact) {
    if (v == null) return "–";
    if (v === 0) return "$0";
    if (v < 0.01) return "<$0.01";
    if (!exact && v >= 1000) return "$" + compact(v);
    return "$" + v.toFixed(v < 100 ? 2 : 0).replace(/\B(?=(\d{3})+(?!\d))/g, ",");
  }
  function compact(v) {
    if (v == null) return "–";
    const a = Math.abs(v);
    if (a >= 1e9) return (v / 1e9).toFixed(a >= 1e10 ? 0 : 1).replace(/\.0$/, "") + "B";
    if (a >= 1e6) return (v / 1e6).toFixed(a >= 1e7 ? 0 : 1).replace(/\.0$/, "") + "M";
    if (a >= 1e4) return (v / 1e3).toFixed(a >= 1e5 ? 0 : 1).replace(/\.0$/, "") + "K";
    return nf.format(Math.round(v));
  }
  function ms(v) {
    if (v == null) return "–";
    if (v < 1000) return Math.round(v) + " ms";
    if (v < 60000) return (v / 1000).toFixed(v < 10000 ? 1 : 0) + " s";
    return (v / 60000).toFixed(1) + " min";
  }
  function pct(v) { return v == null ? "–" : (v * 100 >= 10 || v === 0 ? Math.round(v * 100) : (v * 100).toFixed(1)) + "%"; }
  function dur(sec) {
    if (!sec) return "<1 min";
    if (sec < 60) return sec + " s";
    if (sec < 3600) return Math.round(sec / 60) + " min";
    return (sec / 3600).toFixed(1) + " h";
  }
  function when(iso) {
    if (!iso) return "–";
    const d = new Date(iso), now = new Date();
    const sameDay = d.toDateString() === now.toDateString();
    return sameDay ? d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" })
      : d.toLocaleDateString([], { month: "short", day: "numeric" }) + " " + d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  }
  function ago(iso) {
    if (!iso) return "–";
    const m = Math.round((Date.now() - new Date(iso)) / 60000);
    if (m < 1) return "just now";
    if (m < 60) return m + " min ago";
    if (m < 1440) return Math.round(m / 60) + " h ago";
    return Math.round(m / 1440) + " d ago";
  }
  const SURFACE = { terminal: "Terminal", headless: "Headless / CI", serve: "VS Code / serve", daemon: "Background jobs", eval: "Evaluations", cloud: "Cloud runs", loop: "Loop" };
  const surfaceName = (x) => SURFACE[x] || x || "unknown";

  // ── state
  const state = { days: 7, user: "", project: "", surface: "", model: "", timer: null, data: null };

  function query() {
    const p = new URLSearchParams({ days: String(state.days) });
    for (const k of ["user", "project", "surface", "model"]) if (state[k]) p.set(k, state[k]);
    return p.toString();
  }

  async function load() {
    const main = $("main");
    main.classList.add("loading");
    try {
      // `vmax ops` uses a token; inside V-max Server the admin's sign-in is enough.
      const headers = token() ? { Authorization: "Bearer " + token() } : {};
      const r = await fetch("api/summary?" + query(), { headers, cache: "no-store", credentials: "same-origin" });
      if (r.status === 401 || r.status === 403) {
        if (location.pathname.startsWith("/admin/ops")) notice("Your sign-in has expired. Sign in to V-max Server again.");
        else notice("This page needs the link printed by ", h("code", {}, "vmax ops"), ". Open that link (it carries a one-time token) or restart the command.");
        return;
      }
      if (!r.ok) throw new Error("HTTP " + r.status);
      const d = await r.json();
      state.data = d;
      render(d);
      $("updated").textContent = "Updated " + new Date().toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });
    } catch (e) {
      $("updated").textContent = "Could not reach vmax ops (" + e.message + ") — is it still running?";
    } finally {
      main.classList.remove("loading");
    }
  }

  function notice(...parts) {
    const n = $("notice");
    n.hidden = false;
    n.replaceChildren(...parts.map((p) => (p instanceof Node ? p : document.createTextNode(p))));
  }

  // ── filters
  function fillSelect(id, wrap, values, current, label) {
    const sel = $(id);
    const keep = sel.options[0].cloneNode(true);
    sel.replaceChildren(keep, ...values.map((v) => h("option", { value: v, selected: v === current }, label ? label(v) : v)));
    $(wrap).hidden = values.length < 2 && !current;
  }

  // ── render
  function render(d) {
    const t = d.totals;
    const empty = !t.sessions && !t.model_calls && !t.tool_calls;
    const n = $("notice");
    if (empty) {
      notice(h("b", {}, "No activity in this range yet. "), "Use V-max, then come back: this page refreshes itself. It reads ",
        (d.source && d.source.dirs || []).join(", ") || "your usage log", ".");
    } else if (t.unpriced_calls) {
      notice(h("b", {}, "Spend is a lower bound. "), compact(t.unpriced_calls) + " model call" + (t.unpriced_calls === 1 ? " has" : "s have") +
        " no price set (local or unknown models). Add prices under \"pricing\" in settings to include them.");
    } else n.hidden = true;

    fillSelect("f-user", "f-user-wrap", d.filters.users, state.user);
    fillSelect("f-project", "f-project-wrap", d.filters.projects, state.project);
    fillSelect("f-surface", "f-surface-wrap", d.filters.surfaces, state.surface, surfaceName);
    fillSelect("f-model", "f-model-wrap", d.filters.models, state.model);

    const per = d.range.bucket === "hour" ? "hour" : "day";
    // tiles
    $("t-cost").textContent = money(t.cost_usd);
    put("t-cost-sub", compact(t.input_tokens) + " tokens in · " + compact(t.output_tokens) + " out" + (t.reasoning_tokens ? " (" + compact(t.reasoning_tokens) + " reasoning)" : ""));
    $("t-sessions").textContent = compact(t.sessions);
    put("t-sessions-sub", (t.active_sessions ? h("span", { class: "pill running" }, t.active_sessions + " running now") : "none running") ,
      t.users > 1 ? " · " + t.users + " people" : "");
    $("t-calls").textContent = compact(t.model_calls);
    put("t-calls-sub", "p50 " + ms(t.model_p50_ms) + " · p95 " + ms(t.model_p95_ms),
      t.model_errors ? h("span", { class: "bad" }, " · " + compact(t.model_errors) + " failed") : "");
    $("t-tools").textContent = compact(t.tool_calls);
    put("t-tools-sub", t.tool_calls ? h("span", { class: t.tool_error_rate > 0.1 ? "bad" : "" }, pct(t.tool_error_rate) + " returned errors") : "no tool calls");
    $("t-denied").textContent = compact(t.denials);
    put("t-denied-sub", t.approval_wait_p50_ms != null ? "approvals took " + ms(t.approval_wait_p50_ms) + " (median)" : "no approvals asked");
    $("t-cache").textContent = pct(t.cache_hit_rate);
    put("t-cache-sub", compact(t.cache_read_tokens) + " input tokens read from cache");

    // charts
    $("c-spend-title").textContent = "Spend per " + per;
    $("c-tools-title").textContent = "Tool calls per " + per;
    const maxCost = Math.max(0, ...d.series.map((b) => b.cost_usd));
    $("c-spend-cap").textContent = maxCost ? "Highest: " + money(maxCost) + " in one " + per + "." : "No spend recorded in this range.";
    columnChart("c-spend", d.series, per, [{ key: "cost_usd", name: "Spend", cls: "bar", fmt: money }],
      (b) => [["Spend", money(b.cost_usd, true)], ["Tokens in", compact(b.input_tokens)], ["Tokens out", compact(b.output_tokens)], ["Model calls", compact(b.model_calls)], ["Sessions started", compact(b.sessions)]],
      money);
    const errs = d.series.reduce((a, b) => a + b.tool_errors, 0);
    $("c-tools-cap").textContent = errs ? errs + " of " + compact(t.tool_calls) + " calls returned an error." : "No tool errors in this range.";
    put("c-tools-legend", h("span", {}, h("i", { class: "key", style: "background:var(--series-1)" }), "Succeeded"), h("span", {}, h("i", { class: "key", style: "background:var(--critical)" }), "Returned an error"));
    columnChart("c-tools", d.series.map((b) => Object.assign({}, b, { ok: b.tool_calls - b.tool_errors })), per,
      [{ key: "ok", name: "Succeeded", cls: "bar" }, { key: "tool_errors", name: "Returned an error", cls: "bar err" }],
      (b) => [["Tool calls", compact(b.tool_calls)], ["Returned an error", compact(b.tool_errors)], ["Model calls", compact(b.model_calls)], ["Failed model calls", compact(b.model_errors)]],
      compact);
    tableView("c-spend-table", d.series, per, [["Spend", (b) => money(b.cost_usd, true)], ["Tokens in", (b) => compact(b.input_tokens)], ["Tokens out", (b) => compact(b.output_tokens)], ["Sessions", (b) => b.sessions]]);
    tableView("c-tools-table", d.series, per, [["Tool calls", (b) => b.tool_calls], ["Errors", (b) => b.tool_errors], ["Model calls", (b) => b.model_calls], ["Failed model calls", (b) => b.model_errors]]);

    // models
    put("models", d.models.length ? table(
      [["Model"], ["Calls", 1], ["p50", 1], ["p95", 1], ["Tokens in", 1], ["Tokens out", 1], ["Spend", 1], ["Failed", 1]],
      d.models.map((x) => [modelCell(x.model), compact(x.calls), ms(x.p50_ms), ms(x.p95_ms), compact(x.input_tokens), compact(x.output_tokens),
        x.unpriced_calls === x.calls ? h("span", { class: "dim", title: "No price set for this model" }, "no price") : money(x.cost_usd),
        x.errors ? h("span", { class: "rate bad" }, compact(x.errors)) : "0"])) : empty1("No model calls in this range."));

    // tools
    put("tools", d.tools.length ? table(
      [["Tool"], ["Calls", 1], ["Error rate", 1], ["Stopped", 1], ["p50", 1], ["p95", 1]],
      d.tools.map((x) => {
        const r = x.calls ? x.errors / x.calls : null;
        return [h("span", { class: "mono" }, x.tool), compact(x.calls), h("span", { class: "rate" + (r > 0.2 && x.calls >= 3 ? " bad" : "") }, pct(r)), compact(x.denied), ms(x.p50_ms), ms(x.p95_ms)];
      })) : empty1("No tool calls in this range."));

    // safety
    const dec = d.decisions || {};
    const parts = [
      ["Allowed by your rules", (dec.allow || 0), "var(--series-1)"],
      ["Approved by you", (dec.approved_once || 0) + (dec.approved_always || 0), "var(--series-2)"],
      ["Denied by you", (dec.denied_by_user || 0), "var(--series-3)"],
      ["Blocked by rules or guards", (dec.deny || 0), "var(--series-4)"],
    ];
    const total = parts.reduce((a, p) => a + p[1], 0);
    $("safety-cap").textContent = total ? "How " + compact(total) + " tool calls were decided before they ran." : "No tool calls needed a decision in this range.";
    if (total) {
      const bar = h("div", { class: "segbar", role: "img", "aria-label": parts.map((p) => p[0] + " " + p[1]).join(", ") });
      for (const [name, v, c] of parts) {
        if (!v) continue;
        const share = v / total;
        const blk = h("div", { style: "flex:" + share + " 1 0; background:" + c + (c.includes("series-4") ? "; color:#0b0b0b" : ""), tabindex: "0" }, share >= 0.12 ? pct(share) : "");
        tip(blk, name, [[name, compact(v)], ["Share", pct(share)]]);
        bar.append(blk);
      }
      const legend = h("div", { class: "seglegend" }, parts.filter((p) => p[1]).map((p) => h("span", { style: "--c:" + p[2] }, p[0] + " · " + compact(p[1]))));
      put("decisions", bar, legend);
    } else put("decisions");
    const stopped = d.tools.filter((x) => x.denied).sort((a, b) => b.denied - a.denied).slice(0, 6);
    put("denied", stopped.length ? [h("div", { class: "subhead" }, "Most often stopped"), table([["Tool"], ["Stopped", 1]], stopped.map((x) => [h("span", { class: "mono" }, x.tool), compact(x.denied)]))] : null,
      t.approval_wait_p50_ms != null ? h("p", { class: "caption", style: "margin-top:8px" }, "Waiting for your approval: median " + ms(t.approval_wait_p50_ms) + ", slowest 5% over " + ms(t.approval_wait_p95_ms) + ".") : null);

    // errors
    const kinds = Object.entries(d.error_kinds || {}).sort((a, b) => b[1] - a[1]);
    const KIND = { rate_limit: "Rate limited", overloaded: "Provider overloaded", auth: "Sign-in / key", timeout: "Timed out", context_length: "Too much context", bad_request: "Rejected request", server: "Provider error", network: "Network", other: "Other" };
    put("error-kinds", kinds.length ? h("div", { class: "chips" }, kinds.map(([k, v]) => h("span", { class: "chip" }, KIND[k] || k, h("b", {}, compact(v))))) : null);
    put("errors", d.errors.length ? table([["When"], ["Where"], ["What"], ["Project"]],
      d.errors.slice(0, 12).map((e) => [when(e.ts), e.kind === "model" ? modelCell(e.name) : h("span", { class: "mono" }, e.name || "–"), e.kind === "model" ? (KIND[e.detail] || e.detail) : "Tool returned an error", e.project || "–"])) : empty1("No errors in this range."));

    // people (only when more than one)
    $("people-card").hidden = !(d.users.length > 1);
    if (d.users.length > 1) put("people", table([["Person"], ["Sessions", 1], ["Spend", 1], ["Tool calls", 1], ["Stopped", 1], ["Last active", 1]],
      d.users.map((u) => [u.user, compact(u.sessions), money(u.cost_usd), compact(u.tool_calls), compact(u.denials), ago(u.last_seen)])));

    // sessions
    const team = d.users.length > 1;
    const sessCols = [["Status"], ["Started"], ["Length", 1]].concat(team ? [["Person"]] : []).concat([["Project"], ["From"], ["Model"], ["Spend", 1], ["Calls", 1], ["Errors", 1]]);
    const sessRow = (x) => [h("span", { class: "pill " + x.status }, x.status === "running" ? "Running" : x.status === "failed" ? "Failed" : x.status === "stopped" ? "Stopped" : "Ended"),
        when(x.start), dur(x.duration_s)].concat(team ? [x.user || "–"] : []).concat([x.project || "–", surfaceName(x.surface), modelCell(x.model),
        x.unpriced_calls && !x.cost_usd ? h("span", { class: "dim", title: "No price set for this model" }, "no price") : money(x.cost_usd),
        compact(x.model_calls + x.tool_calls), x.errors ? h("span", { class: "rate bad" }, compact(x.errors)) : "0"]);
    const first = d.sessions.slice(0, 15), rest = d.sessions.slice(15);
    put("sessions", d.sessions.length ? [h("div", { class: "scroll" }, table(sessCols, first.map(sessRow))),
      rest.length ? h("details", { class: "more" }, h("summary", {}, "Show " + rest.length + " more"), h("div", { class: "scroll" }, table(sessCols, rest.map(sessRow)))) : null]
      : empty1("No sessions in this range."));

    // projects
    put("projects", d.projects.length ? table([["Project"], ["Sessions", 1], ["Spend", 1], ["Tool calls", 1], ["Last active", 1]],
      d.projects.map((p) => [p.project, compact(p.sessions), money(p.cost_usd), compact(p.tool_calls), ago(p.last_seen)])) : empty1("No projects in this range."));

    const src = d.source || {};
    $("source").textContent = "Reading " + (src.dirs || []).join(", ") + " · " + compact(src.files || 0) + " file" + (src.files === 1 ? "" : "s") + ", " +
      compact(src.records || 0) + " records in range · times in your local time zone · read-only";
  }

  // "anthropic/claude-sonnet-5-5" → name, with the provider as a quiet second line
  function modelCell(spec) {
    if (!spec) return "–";
    const i = spec.indexOf("/");
    if (i < 0) return h("span", { class: "mono" }, spec);
    return h("span", { class: "model" }, h("span", { class: "mono" }, spec.slice(i + 1)), h("span", { class: "prov" }, spec.slice(0, i)));
  }

  function empty1(text) { return h("div", { class: "empty" }, text); }

  function table(cols, rows) {
    return h("div", { class: "scroll" }, h("table", { class: "tbl" },
      h("thead", {}, h("tr", {}, cols.map(([c, num]) => h("th", { class: num ? "num" : null }, c)))),
      h("tbody", {}, rows.map((r) => h("tr", {}, r.map((v, i) => h("td", { class: cols[i][1] ? "num" : null }, v)))))));
  }

  function bucketLabel(iso, per, long) {
    const d = new Date(iso);
    if (per === "hour") return long ? d.toLocaleString([], { weekday: "short", hour: "2-digit", minute: "2-digit" }) : d.toLocaleTimeString([], { hour: "2-digit" });
    return d.toLocaleDateString([], long ? { weekday: "short", month: "short", day: "numeric" } : { month: "short", day: "numeric" });
  }

  function tableView(id, series, per, cols) {
    const rows = series.slice().reverse().filter((b) => cols.some(([, f]) => String(f(b)) !== "0" && f(b) !== "$0"));
    put(id, rows.length ? table([[per === "hour" ? "Hour" : "Day"]].concat(cols.map(([c]) => [c, 1])), rows.map((b) => [bucketLabel(b.start, per, true)].concat(cols.map(([, f]) => f(b))))) : empty1("Nothing recorded."));
  }

  // ── tooltip
  const tipEl = $("tip");
  function showTip(e, title, rows) {
    tipEl.replaceChildren(h("div", { class: "t" }, title), ...rows.map(([k, v, c]) => h("div", { class: "r" }, h("span", { class: "k" }, c ? h("i", { style: "background:" + c }) : null, k), h("b", {}, v))));
    tipEl.hidden = false;
    const r = e.target.getBoundingClientRect ? e.target.getBoundingClientRect() : { left: 0, top: 0, width: 0 };
    const x = e.clientX != null && e.type !== "focus" ? e.clientX : r.left + r.width / 2;
    const y = e.clientY != null && e.type !== "focus" ? e.clientY : r.top;
    const w = tipEl.offsetWidth, hgt = tipEl.offsetHeight;
    tipEl.style.left = Math.min(window.innerWidth - w - 8, Math.max(8, x + 14)) + "px";
    tipEl.style.top = Math.max(8, y - hgt - 12) + "px";
  }
  function hideTip() { tipEl.hidden = true; }
  function tip(el, title, rows) {
    el.addEventListener("pointermove", (e) => showTip(e, title, rows));
    el.addEventListener("pointerleave", hideTip);
    el.addEventListener("focus", (e) => showTip(e, title, rows));
    el.addEventListener("blur", hideTip);
  }

  // ── column chart: one baseline, thin columns, 4px rounded tops, 2px gap between stacked parts
  function niceMax(v) {
    if (v <= 0) return 1;
    const p = Math.pow(10, Math.floor(Math.log10(v)));
    for (const k of [1, 2, 2.5, 5, 10]) if (k * p >= v) return k * p;
    return 10 * p;
  }
  function columnChart(id, series, per, layers, tipRows, axisFmt) {
    const box = $(id);
    const W = Math.max(320, box.clientWidth || 560), H = 190, padL = 52, padR = 8, padT = 10, padB = 26;
    const pw = W - padL - padR, ph = H - padT - padB;
    const totals = series.map((b) => layers.reduce((a, l) => a + (b[l.key] || 0), 0));
    const max = niceMax(Math.max(0, ...totals));
    const n = Math.max(1, series.length), slot = pw / n, bw = Math.max(2, Math.min(24, slot * 0.6));
    const y = (v) => padT + ph - (v / max) * ph;
    const svg = s("svg", { viewBox: `0 0 ${W} ${H}`, "aria-hidden": "true" });
    for (let i = 0; i <= 4; i++) {
      const v = (max / 4) * i, yy = Math.round(y(v)) + 0.5;
      svg.append(s("line", { class: i ? "gridline" : "baseline", x1: padL, x2: W - padR, y1: yy, y2: yy }));
      svg.append(s("text", { class: "tick", x: padL - 8, y: yy + 4, "text-anchor": "end" }, axisFmt(v)));
    }
    // x labels: about 7 evenly spaced
    const every = Math.max(1, Math.ceil(n / 7));
    series.forEach((b, i) => {
      if (i % every === 0 || i === n - 1 && n - 1 - i < every) {
        if (i !== n - 1 && n - 1 - i < every / 2 && i % every === 0 && i !== 0) return;
        svg.append(s("text", { class: "tick", x: padL + slot * i + slot / 2, y: H - 8, "text-anchor": "middle" }, bucketLabel(b.start, per)));
      }
    });
    const hl = s("rect", { class: "hl", x: 0, y: padT, width: slot, height: ph, rx: 4, visibility: "hidden" });
    svg.append(hl);
    let maxI = -1;
    totals.forEach((v, i) => { if (v > 0 && (maxI < 0 || v > totals[maxI])) maxI = i; });
    series.forEach((b, i) => {
      const cx = padL + slot * i + slot / 2, x = cx - bw / 2;
      const g = s("g", {});
      let acc = 0;
      const parts = layers.map((l) => ({ l, v: b[l.key] || 0 })).filter((p) => p.v > 0);
      parts.forEach((p, j) => {
        const y0 = y(acc), y1 = y(acc + p.v);
        const gap = j > 0 ? 2 : 0, top = j === parts.length - 1;
        const hh = Math.max(1, y0 - y1 - gap);
        const r = top ? Math.min(4, hh, bw / 2) : 0;
        const yb = y0 - gap;
        // rounded top corners only; square at the baseline
        const d = `M${x},${yb} V${yb - hh + r} Q${x},${yb - hh} ${x + r},${yb - hh} H${x + bw - r} Q${x + bw},${yb - hh} ${x + bw},${yb - hh + r} V${yb} Z`;
        g.append(s("path", { class: p.l.cls, d }));
        acc += p.v;
      });
      const hit = s("rect", { class: "hit", x: padL + slot * i, y: padT, width: slot, height: ph + 4, tabindex: "0", role: "img",
        "aria-label": bucketLabel(b.start, per, true) + ": " + tipRows(b).map((r) => r[0] + " " + r[1]).join(", ") });
      const rows = tipRows(b).map((r, k) => k < layers.length && layers.length > 1 ? [r[0], r[1], k === 0 ? "var(--series-1)" : "var(--critical)"] : r);
      hit.addEventListener("pointermove", (e) => { hl.setAttribute("x", padL + slot * i); hl.setAttribute("visibility", "visible"); showTip(e, bucketLabel(b.start, per, true), rows); });
      hit.addEventListener("focus", (e) => { hl.setAttribute("x", padL + slot * i); hl.setAttribute("visibility", "visible"); showTip(e, bucketLabel(b.start, per, true), rows); });
      const off = () => { hl.setAttribute("visibility", "hidden"); hideTip(); };
      hit.addEventListener("pointerleave", off);
      hit.addEventListener("blur", off);
      svg.append(g, hit);
      // label only the highest column
      if (i === maxI && layers.length === 1) {
        svg.append(s("text", { class: "endlabel", x: cx, y: Math.max(padT + 10, y(totals[i]) - 6), "text-anchor": "middle" }, layers[0].fmt ? layers[0].fmt(totals[i]) : compact(totals[i])));
      }
    });
    box.replaceChildren(svg);
    box.setAttribute("aria-label", "Column chart; use the table view below for every value.");
  }

  // ── wiring
  for (const b of document.querySelectorAll("#range button")) {
    b.addEventListener("click", () => {
      for (const x of document.querySelectorAll("#range button")) x.setAttribute("aria-checked", x === b ? "true" : "false");
      state.days = Number(b.dataset.days);
      load();
    });
  }
  for (const k of ["user", "project", "surface", "model"]) {
    $("f-" + k).addEventListener("change", (e) => { state[k] = e.target.value; load(); });
  }
  $("refresh").addEventListener("click", load);
  function schedule() {
    clearInterval(state.timer);
    if ($("auto").checked) state.timer = setInterval(() => { if (!document.hidden) load(); }, 15000);
  }
  $("auto").addEventListener("change", schedule);
  let resizeT;
  window.addEventListener("resize", () => { clearTimeout(resizeT); resizeT = setTimeout(() => state.data && render(state.data), 150); });
  schedule();
  load();
})();
