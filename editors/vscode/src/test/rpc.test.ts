// Plain-Node tests: the RPC client against a real `venus serve --stdio` (mock model), the new
// server methods, and the webview script (runs, escapes HTML).
import * as assert from "assert";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import * as vm from "vm";
import { execFileSync } from "child_process";
import { VenusRpc, Notification } from "../rpc";
import { chatHtml } from "../webview";

const BIN = process.env.VENUS_BIN || path.resolve(__dirname, "../../../../target/debug/venus");

function waitFor(rpc: VenusRpc, pred: (n: Notification) => boolean, ms = 20000): Promise<Notification> {
  return new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error("timeout")), ms);
    const h = (n: Notification) => { if (pred(n)) { clearTimeout(t); rpc.off("notification", h); resolve(n); } };
    rpc.on("notification", h);
  });
}

async function rpcTest(): Promise<void> {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "venus-vsc-"));
  const home = path.join(tmp, "home"), repo = path.join(tmp, "repo");
  fs.mkdirSync(home); fs.mkdirSync(repo);
  execFileSync("git", ["init", "-q"], { cwd: repo });
  fs.writeFileSync(path.join(repo, "a.py"), "x = 1\n");
  const script = path.join(tmp, "s.json");
  fs.writeFileSync(script, JSON.stringify([
    [{ tool: "Read", input: { file_path: "a.py" } }],
    [{ tool: "Edit", input: { file_path: "a.py", old_string: "x = 1", new_string: "x = 2" } }],
    [{ thinking: "x should become 2" }, { text: "**done**" }],
  ]));
  const env = { ...process.env, VENUS_HOME: home, VENUS_MOCK_SCRIPT: script, VENUS_NO_KEYCHAIN: "1" };
  delete (env as any).ANTHROPIC_API_KEY;
  const rpc = new VenusRpc(BIN, repo, env);
  rpc.start();
  const info = await rpc.call("initialize", {});
  assert.strictEqual(info.protocolVersion, 1);

  // Missing key → structured error the UI turns into a sign-in card.
  const err: any = await rpc.call("session/create", { cwd: repo, model: "anthropic/claude-sonnet-5-5" }).catch((e) => e);
  assert.deepStrictEqual(err.data, { kind: "auth", provider: "anthropic" });
  const auth = await rpc.call("auth/status");
  assert.ok(auth.providers.some((p: any) => p.name === "anthropic" && p.needsKey && !p.hasKey));
  const cmds = await rpc.call("commands/list", { cwd: repo });
  assert.ok(cmds.commands.some((c: any) => c.name === "review"));
  const models = await rpc.call("models/list");
  assert.ok(models.suggested.length >= 3);

  const s = await rpc.call("session/create", { cwd: repo, model: "mock/m" });
  const appr = waitFor(rpc, (n) => n.method === "approval/request");
  await rpc.call("session/send", { sessionId: s.sessionId, text: "bump x" });
  const a = await appr;
  assert.ok(a.params.preview.includes("+x = 2"));
  assert.strictEqual(a.params.files.length, 1);
  assert.strictEqual(a.params.files[0].original, "x = 1\n");
  assert.strictEqual(a.params.files[0].proposed, "x = 2\n");
  const events: any[] = [];
  rpc.on("notification", (n: Notification) => { if (n.method === "session/event") events.push(n.params.event); });
  const done = waitFor(rpc, (n) => n.method === "session/event" && n.params.event.type === "done");
  await rpc.call("approval/respond", { requestId: a.params.requestId, decision: "once" });
  const d = await done;
  assert.strictEqual(d.params.event.result, "**done**");
  // Thinking streams and then arrives whole, before the reply.
  const kinds = events.map((e) => e.type);
  assert.ok(kinds.includes("thinking_delta"), kinds.join(","));
  const th = events.find((e) => e.type === "thinking");
  assert.strictEqual(th.text, "x should become 2");
  assert.ok(kinds.indexOf("thinking") < kinds.indexOf("assistant_text"));
  // Reasoning controls.
  const r = await rpc.call("session/setReasoning", { sessionId: s.sessionId, effort: "high" });
  assert.strictEqual(r.effort, "high");
  const st = await rpc.call("session/status", { sessionId: s.sessionId });
  assert.strictEqual(st.reasoning.label, "effort high");
  await assert.rejects(rpc.call("session/setReasoning", { sessionId: s.sessionId, effort: "huge" }));
  const off = await rpc.call("session/setReasoning", { sessionId: s.sessionId, thinking: "off", show: false });
  assert.strictEqual(off.label, "thinking off");
  assert.strictEqual(off.show, false);
  const hist = await rpc.call("session/history", { sessionId: s.sessionId });
  assert.ok(hist.messages.some((m: any) => m.content.some((b: any) => b.type === "thinking" && b.text === "x should become 2")));
  assert.strictEqual(fs.readFileSync(path.join(repo, "a.py"), "utf8"), "x = 2\n");
  await assert.rejects(rpc.call("no/such"));
  rpc.stop();
  console.log("rpc: ok");
}

function webviewTest(): void {
  const html = chatHtml("vscode-resource:", "N0NCE", "chat.js", "chat.css", "icon.png");
  assert.ok(html.includes("script-src 'nonce-N0NCE'"));
  assert.ok(!/unsafe-inline/.test(html));
  const js = fs.readFileSync(path.resolve(__dirname, "../../media/chat.js"), "utf8");
  // A tiny DOM stub, enough for the script to boot and expose md().
  const node = (): any => ({
    appendChild() {}, remove() {}, addEventListener() {}, querySelector: () => node(), querySelectorAll: () => [], insertBefore() {},
    setSelectionRange() {}, focus() {}, scrollIntoView() {}, classList: { toggle() {}, add() {}, remove() {}, contains: () => false },
    style: {}, dataset: {}, children: [], value: "", selectionStart: 0, scrollHeight: 0, scrollTop: 0, clientHeight: 0, textContent: "", innerHTML: "",
  });
  const posted: any[] = [];
  const ctx: any = {
    acquireVsCodeApi: () => ({ postMessage: (m: any) => posted.push(m) }),
    document: { getElementById: node, createElement: node, querySelector: () => null, querySelectorAll: () => [], activeElement: null },
    addEventListener() {},
    setTimeout, setInterval, clearInterval, console,
  };
  ctx.window = ctx;
  vm.createContext(ctx);
  vm.runInContext(js, ctx);
  assert.ok(posted.some((m) => m.type === "ready"));
  const md = (s: string) => vm.runInContext(`md(${JSON.stringify(s)})`, ctx) as string;
  const out = md("<img src=x onerror=alert(1)> **b** `c`\n```js\n<script>\n```");
  assert.ok(!out.includes("<img") && !out.includes("<script>"), out);
  assert.ok(out.includes("<b>b</b>") && out.includes("<code>c</code>") && out.includes("&lt;script&gt;"), out);
  const link = md("[x](javascript:alert(1)) [y](https://ok.dev)");
  assert.ok(!link.includes('href="javascript'), link);
  assert.ok(link.includes('href="https://ok.dev"'), link);
  const t = md("| a | b |\n|---|---|\n| 1 | 2 |\n\n- one\n- two\n\n1. x");
  assert.ok(t.includes("<th>a</th>") && t.includes("<td>2</td>") && t.includes("<ul><li>one</li>") && t.includes("<ol><li>x</li></ol>"), t);
  // Thinking events render without errors (live block, then the final text).
  vm.runInContext(`onAgentEvent({type:"thinking_delta",agent:"main",text:"hmm"});
    onAgentEvent({type:"text_delta",agent:"main",text:"Hi"});
    onAgentEvent({type:"thinking",agent:"main",text:"hmm, yes"});
    onAgentEvent({type:"assistant_text",agent:"main",text:"Hi"});
    onAgentEvent({type:"thinking",agent:"other",text:"no stream"});`, ctx);
  console.log("webview: ok");
}

(async () => {
  webviewTest();
  await rpcTest();
})().catch((e) => { console.error(e); process.exit(1); });
