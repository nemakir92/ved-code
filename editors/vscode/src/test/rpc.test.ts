// Plain-Node tests: the RPC client against a real `venus serve --stdio` (mock model), and the
// webview script (syntax, markdown escaping).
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
    [{ text: "**done**" }],
  ]));
  const rpc = new VenusRpc(BIN, repo, { ...process.env, VENUS_HOME: home, VENUS_MOCK_SCRIPT: script, VENUS_NO_KEYCHAIN: "1" });
  rpc.start();
  const info = await rpc.call("initialize", {});
  assert.strictEqual(info.protocolVersion, 1);
  const s = await rpc.call("session/create", { cwd: repo, model: "mock/m" });
  const appr = waitFor(rpc, (n) => n.method === "approval/request");
  await rpc.call("session/send", { sessionId: s.sessionId, text: "bump x" });
  const a = await appr;
  assert.ok(a.params.preview.includes("+x = 2"));
  const done = waitFor(rpc, (n) => n.method === "session/event" && n.params.event.type === "done");
  await rpc.call("approval/respond", { requestId: a.params.requestId, decision: "once" });
  const d = await done;
  assert.strictEqual(d.params.event.result, "**done**");
  assert.strictEqual(fs.readFileSync(path.join(repo, "a.py"), "utf8"), "x = 2\n");
  await assert.rejects(rpc.call("no/such"));
  rpc.stop();
  console.log("rpc: ok");
}

function webviewTest(): void {
  const html = chatHtml("vscode-resource:", "N0NCE");
  assert.ok(html.includes("script-src 'nonce-N0NCE'"));
  const js = html.split('<script nonce="N0NCE">')[1].split("</script>")[0];
  new vm.Script(js); // syntax
  // Run it with a tiny DOM stub and check the markdown renderer escapes HTML.
  const el = () => ({ appendChild: () => undefined, addEventListener: () => undefined, classList: { toggle() {}, add() {} }, querySelector: () => null, querySelectorAll: () => [], style: {}, scrollHeight: 0, scrollTop: 0, clientHeight: 0 });
  const ctx: any = { acquireVsCodeApi: () => ({ postMessage: () => undefined }), document: { getElementById: el, createElement: el }, window: { addEventListener: () => undefined }, console };
  vm.createContext(ctx);
  vm.runInContext(js, ctx);
  const out = vm.runInContext('md("<img src=x onerror=alert(1)> **b** `c`\\n```js\\n<script>\\n```")', ctx);
  assert.ok(!out.includes("<img"), out);
  assert.ok(!out.includes("<script>"), out);
  assert.ok(out.includes("<b>b</b>") && out.includes("<code>c</code>") && out.includes("&lt;script&gt;"), out);
  const link = vm.runInContext('md("[x](javascript:alert(1)) [y](https://ok.dev)")', ctx);
  assert.ok(!link.includes('href="javascript'), link);
  assert.ok(link.includes('href="https://ok.dev"'), link);
  console.log("webview: ok");
}

(async () => {
  webviewTest();
  await rpcTest();
})().catch((e) => { console.error(e); process.exit(1); });
