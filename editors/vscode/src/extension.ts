import * as vscode from "vscode";
import * as fs from "fs";
import * as os from "os";
import * as path from "path";
import { Notification, VenusRpc } from "./rpc";
import { chatHtml } from "./webview";

const PROPOSED = "venus-proposed";
type Mode = "default" | "accept-edits" | "plan";

// ───────────────────────────── proposed file contents for native diffs ─────────────────────────────

class ProposedDocs implements vscode.TextDocumentContentProvider {
  private docs = new Map<string, string>();
  private emitter = new vscode.EventEmitter<vscode.Uri>();
  onDidChange = this.emitter.event;
  set(uri: vscode.Uri, text: string): void {
    this.docs.set(uri.toString(), text);
    this.emitter.fire(uri);
  }
  drop(prefix: string): void {
    for (const k of [...this.docs.keys()]) if (k.startsWith(prefix)) this.docs.delete(k);
  }
  provideTextDocumentContent(uri: vscode.Uri): string {
    return this.docs.get(uri.toString()) ?? "";
  }
}

interface PendingDiff {
  session: ChatSession;
  requestId: string;
  uris: vscode.Uri[];
}

// ───────────────────────────── one venus serve per workspace folder ─────────────────────────────

class Server {
  rpc: VenusRpc | undefined;
  private starting: Promise<VenusRpc> | undefined;
  readonly sessions = new Map<string, ChatSession>();
  commands: any[] | undefined;

  constructor(readonly cwd: string, private log: vscode.OutputChannel) {}

  get(): Promise<VenusRpc> {
    if (this.rpc?.running) return Promise.resolve(this.rpc);
    if (!this.starting) {
      this.starting = (async () => {
        const bin = vscode.workspace.getConfiguration("venus").get<string>("path") || "venus";
        const rpc = new VenusRpc(bin, this.cwd);
        rpc.on("log", (s: string) => this.log.append(s));
        rpc.on("notification", (n: Notification) => this.route(n));
        rpc.on("exit", (e: Error) => {
          this.log.appendLine(String(e.message));
          for (const s of this.sessions.values()) s.serverStopped(e.message);
          this.sessions.clear();
          this.rpc = undefined;
        });
        rpc.start();
        await rpc.call("initialize", { clientInfo: { name: "vscode", version: vscode.version } });
        this.rpc = rpc;
        return rpc;
      })().catch((e) => {
        const msg = String(e?.message ?? e);
        throw new Error(
          /ENOENT|spawn/.test(msg)
            ? "Couldn't start `venus`. Install it (curl … install.sh | sh) or set “Venus: Path” to the binary. In WSL, open this folder with “Connect to WSL” first."
            : msg
        );
      }).finally(() => (this.starting = undefined));
    }
    return this.starting;
  }

  private route(n: Notification): void {
    const sid = n.params?.sessionId;
    const s = sid ? this.sessions.get(sid) : undefined;
    if (s) s.onNotification(n);
    else if (n.method === "session/event" && sid === "") for (const x of this.sessions.values()) x.onNotification(n);
  }
}

// ───────────────────────────── a chat bound to one webview ─────────────────────────────

class ChatSession {
  sessionId: string | undefined;
  private mode: Mode;
  private model = "";
  private disposed = false;
  private webviewReady = false;
  private queue: any[] = [];
  private includeContext = true;
  private statusTimer: NodeJS.Timeout | undefined;

  constructor(private ext: Venus, private webview: vscode.Webview, readonly server: Server, readonly title: string) {
    this.mode = (vscode.workspace.getConfiguration("venus").get<string>("permissionMode") as Mode) || "default";
    const media = vscode.Uri.joinPath(ext.extensionUri, "media");
    webview.options = { enableScripts: true, localResourceRoots: [media] };
    webview.html = chatHtml(
      webview.cspSource,
      nonce(),
      webview.asWebviewUri(vscode.Uri.joinPath(media, "chat.js")).toString(),
      webview.asWebviewUri(vscode.Uri.joinPath(media, "chat.css")).toString(),
      webview.asWebviewUri(vscode.Uri.joinPath(media, "icon.png")).toString()
    );
    webview.onDidReceiveMessage((m) => this.fromWebview(m).catch((e) => this.showError(e)));
  }

  post(m: any): void {
    if (this.webviewReady) this.webview.postMessage(m);
    else this.queue.push(m);
  }

  private showError(e: any): void {
    if (e?.data?.kind === "auth") {
      this.post({ type: "signin", provider: e.data.provider, message: String(e.message) });
      void this.sendAuthStatus();
      return;
    }
    this.post({ type: "error", text: String(e?.message ?? e) });
  }

  private async sendAuthStatus(): Promise<void> {
    try {
      const rpc = await this.server.get();
      const [auth, models] = await Promise.all([rpc.call("auth/status"), rpc.call("models/list")]);
      this.post({ type: "auth", auth, models });
    } catch {
      /* the sign-in card works without it */
    }
  }

  // ── lifecycle ──

  async start(resume?: string): Promise<void> {
    const rpc = await this.server.get();
    if (this.sessionId) {
      this.server.sessions.delete(this.sessionId);
      await rpc.call("session/close", { sessionId: this.sessionId }).catch(() => undefined);
      this.sessionId = undefined;
    }
    this.post({ type: "starting" });
    const params: any = { cwd: this.server.cwd, permissionMode: this.mode };
    const model = vscode.workspace.getConfiguration("venus").get<string>("model");
    if (model) params.model = model;
    if (resume) params.resume = resume;
    if (this.ext.trusted.has(this.server.cwd)) params.trustProject = true;
    const s = await rpc.call("session/create", params);
    this.sessionId = s.sessionId;
    this.model = s.model;
    this.server.sessions.set(s.sessionId, this);
    this.post({ type: "session", info: s, mode: this.mode });
    if (resume) {
      const h = await rpc.call("session/history", { sessionId: s.sessionId });
      this.post({ type: "history", messages: h.messages });
    }
    for (const w of s.warnings ?? []) this.post({ type: "notice", text: w });
    if (s.projectSettingsUntrusted) {
      this.post({ type: "trustPrompt" });
    }
    this.pushContext();
  }

  serverStopped(msg: string): void {
    this.sessionId = undefined;
    this.post({ type: "stopped", text: msg });
  }

  dispose(): void {
    this.disposed = true;
    if (this.sessionId) {
      this.server.sessions.delete(this.sessionId);
      this.server.rpc?.call("session/close", { sessionId: this.sessionId }).catch(() => undefined);
    }
  }

  // ── webview → extension ──

  private async fromWebview(m: any): Promise<void> {
    switch (m.type) {
      case "ready":
        this.webviewReady = true;
        for (const q of this.queue.splice(0)) this.webview.postMessage(q);
        if (!this.sessionId) await this.start();
        break;
      case "send":
        await this.send(m.text);
        break;
      case "approval":
        await this.respondApproval(m.requestId, m.decision, m.feedback);
        break;
      case "plan":
        await (await this.server.get()).call("plan/respond", { requestId: m.requestId, mode: m.mode });
        break;
      case "confirm":
        await (await this.server.get()).call("confirm/respond", { requestId: m.requestId, yes: m.yes });
        break;
      case "interrupt":
        if (this.sessionId) await (await this.server.get()).call("session/interrupt", { sessionId: this.sessionId });
        break;
      case "setMode":
        await this.setMode(m.mode);
        break;
      case "pickModel":
        await this.pickModel();
        break;
      case "pickEffort":
        await this.pickEffort();
        break;
      case "newChat":
        this.post({ type: "clear" });
        await this.start();
        break;
      case "history":
        await this.pickHistory();
        break;
      case "openDiff":
        await this.ext.openDiffs(this, m.requestId, m.files);
        break;
      case "openFile":
        await openFile(this.server.cwd, m.path, m.line);
        break;
      case "files": {
        const list = await this.ext.workspaceFiles(this.server.cwd);
        this.post({ type: "files", query: m.query, items: fuzzy(list, m.query).slice(0, 12) });
        break;
      }
      case "commands": {
        if (!this.server.commands) {
          const r = await (await this.server.get()).call("commands/list", { cwd: this.server.cwd });
          this.server.commands = r.commands;
        }
        this.post({ type: "commands", items: this.server.commands });
        break;
      }
      case "toggleContext":
        this.includeContext = !this.includeContext;
        this.pushContext();
        break;
      case "image": {
        const dir = path.join(os.tmpdir(), "venus-images");
        fs.mkdirSync(dir, { recursive: true });
        const ext = (m.mime.split("/")[1] || "png").replace("jpeg", "jpg");
        const file = path.join(dir, `paste-${Date.now()}.${ext}`);
        fs.writeFileSync(file, Buffer.from(m.data, "base64"));
        this.post({ type: "insert", text: `@${file} ` });
        break;
      }
      case "signin":
        await this.signIn(m.provider, m.key, m.model);
        break;
      case "trust":
        this.ext.trusted.add(this.server.cwd);
        this.post({ type: "clear" });
        await this.start();
        break;
      case "reviewSettings":
        await vscode.window.showTextDocument(vscode.Uri.file(path.join(this.server.cwd, ".venus", "settings.json")));
        break;
      case "openUrl":
        if (/^https:\/\//.test(m.url)) await vscode.env.openExternal(vscode.Uri.parse(m.url));
        break;
    }
  }

  private async signIn(provider: string, key: string, model?: string): Promise<void> {
    const rpc = await this.server.get();
    try {
      if (key) {
        await rpc.call("auth/login", { provider, key, model });
      } else if (model) {
        await vscode.workspace.getConfiguration("venus").update("model", model, vscode.ConfigurationTarget.Global);
      }
      this.post({ type: "signedIn", provider });
      await this.start();
    } catch (e: any) {
      this.post({ type: "signinError", text: String(e?.message ?? e) });
    }
  }

  async send(text: string): Promise<void> {
    if (!this.sessionId) await this.start();
    const ctx = this.includeContext && !text.startsWith("/") ? editorContext(this.server.cwd) : "";
    this.post({ type: "user", text });
    await (await this.server.get()).call("session/send", { sessionId: this.sessionId, text: ctx ? `${text}\n\n${ctx}` : text });
  }

  async setMode(mode: Mode): Promise<void> {
    this.mode = mode;
    if (this.sessionId) await (await this.server.get()).call("session/setMode", { sessionId: this.sessionId, mode });
    this.post({ type: "mode", mode });
  }

  /** Reasoning effort / thinking for this session (session/setReasoning). */
  async pickEffort(): Promise<void> {
    if (!this.sessionId) return;
    const rpc = await this.server.get();
    const now = (await rpc.call("session/status", { sessionId: this.sessionId })).reasoning ?? {};
    const items: (vscode.QuickPickItem & { set: any })[] = [
      { label: "Default", description: "the model decides", set: { effort: "default", thinking: "auto" } },
      { label: "Low", description: "fast; little or no thinking", set: { effort: "low" } },
      { label: "Medium", set: { effort: "medium" } },
      { label: "High", set: { effort: "high" } },
      { label: "Extra high", description: "xhigh", set: { effort: "xhigh" } },
      { label: "Max", description: "deepest reasoning, slowest", set: { effort: "max" } },
      { label: "Thinking off", description: "no reasoning step", set: { thinking: "off" } },
      { label: now.show === false ? "Show thinking" : "Hide thinking", description: "the model still thinks either way", set: { show: now.show === false } },
    ];
    const pick = await vscode.window.showQuickPick(items, { placeHolder: `Reasoning (now ${now.label ?? "default"})` });
    if (!pick) return;
    try {
      const params: any = { sessionId: this.sessionId, ...pick.set };
      if (pick.set.effort && pick.set.effort !== "default" && now.thinking === "off") params.thinking = "auto";
      const r = await rpc.call("session/setReasoning", params);
      this.post({ type: "reasoning", reasoning: r });
    } catch (e: any) {
      vscode.window.showWarningMessage(`Venus: ${e?.message ?? e}`);
    }
  }

  private async pickModel(): Promise<void> {
    const rpc = await this.server.get();
    const r = await rpc.call("models/list");
    const items: vscode.QuickPickItem[] = r.suggested.map((m: any) => ({ label: m.id, description: m.label, picked: m.id === this.model }));
    items.push({ label: "Other…", description: "any provider/model, e.g. ollama/qwen2.5-coder:32b" });
    const pick = await vscode.window.showQuickPick(items, { placeHolder: `Model (now ${this.model})` });
    if (!pick) return;
    let id = pick.label;
    if (id === "Other…") {
      const v = await vscode.window.showInputBox({ prompt: "provider/model", value: this.model });
      if (!v) return;
      id = v;
    }
    await this.send(`/model ${id}`);
    this.model = id;
    this.post({ type: "model", model: id });
  }

  async pickHistory(): Promise<void> {
    const rpc = await this.server.get();
    const r = await rpc.call("session/list", { cwd: this.server.cwd });
    const items = r.sessions
      .filter((s: any) => s.sessionId !== this.sessionId)
      .slice(0, 40)
      .map((s: any) => ({ label: s.preview || "(empty)", description: s.modified, id: s.sessionId }));
    if (!items.length) {
      vscode.window.showInformationMessage("No earlier conversations in this workspace.");
      return;
    }
    const pick: any = await vscode.window.showQuickPick(items, { placeHolder: "Resume a conversation" });
    if (pick) {
      this.post({ type: "clear" });
      await this.start(pick.id);
    }
  }

  async respondApproval(requestId: string, decision: string, feedback?: string): Promise<void> {
    await (await this.server.get()).call("approval/respond", { requestId, decision, feedback });
    this.post({ type: "approvalDone", requestId, decision });
    await this.ext.closeDiffs(requestId);
  }

  pushContext(): void {
    const ed = vscode.window.activeTextEditor;
    if (!ed || ed.document.uri.scheme !== "file") {
      this.post({ type: "context", file: null, include: this.includeContext });
      return;
    }
    const rel = vscode.workspace.asRelativePath(ed.document.uri);
    const sel = ed.selection.isEmpty ? null : { start: ed.selection.start.line + 1, end: ed.selection.end.line + 1 };
    this.post({ type: "context", file: rel, selection: sel, include: this.includeContext });
  }

  // ── server → webview ──

  onNotification(n: Notification): void {
    if (this.disposed) return;
    const p = n.params ?? {};
    switch (n.method) {
      case "session/event": {
        this.post({ type: "event", event: p.event });
        if (p.event.type === "usage" || p.event.type === "done") this.refreshStatus();
        break;
      }
      case "session/output":
        this.post({ type: "output", text: p.text });
        break;
      case "approval/request": {
        this.post({ type: "approval", req: p });
        const auto = vscode.workspace.getConfiguration("venus").get<boolean>("showDiffsInEditor", true);
        if (auto && p.files?.length) void this.ext.openDiffs(this, p.requestId, p.files);
        break;
      }
      case "plan/request":
        this.post({ type: "plan", req: p });
        break;
      case "confirm/request":
        this.post({ type: "confirm", req: p });
        break;
      case "session/focus":
        this.post({ type: "notice", text: `Now talking to ${p.agent}` });
        break;
    }
  }

  private refreshStatus(): void {
    if (this.statusTimer) return;
    this.statusTimer = setTimeout(async () => {
      this.statusTimer = undefined;
      if (!this.sessionId || !this.server.rpc) return;
      try {
        const s = await this.server.rpc.call("session/status", { sessionId: this.sessionId });
        this.post({ type: "stats", stats: s });
        if (s.reasoning) this.post({ type: "reasoning", reasoning: s.reasoning });
        this.ext.setStatus(s);
      } catch {
        /* closed */
      }
    }, 300);
  }
}

// ───────────────────────────── helpers ─────────────────────────────

function editorContext(cwd: string): string {
  const ed = vscode.window.activeTextEditor;
  if (!ed || ed.document.uri.scheme !== "file") return "";
  const rel = path.relative(cwd, ed.document.uri.fsPath);
  if (rel.startsWith("..")) return "";
  if (ed.selection.isEmpty) return `<ide_context>The user has ${rel} open in the editor.</ide_context>`;
  const a = ed.selection.start.line + 1;
  const b = ed.selection.end.line + 1;
  const code = ed.document.getText(ed.selection).slice(0, 20000);
  return `<ide_context>The user selected lines ${a}-${b} of ${rel}:\n\`\`\`${ed.document.languageId}\n${code}\n\`\`\`</ide_context>`;
}

export function fuzzy(list: string[], q: string): string[] {
  const query = (q || "").toLowerCase();
  if (!query) return list.slice(0, 50);
  const scored: [number, string][] = [];
  for (const f of list) {
    const l = f.toLowerCase();
    let i = 0, score = 0, last = -1;
    for (const ch of query) {
      const j = l.indexOf(ch, last + 1);
      if (j < 0) { score = -1; break; }
      score += j === last + 1 ? 3 : 1;
      if (j === l.lastIndexOf("/") + 1) score += 2;
      last = j;
      i++;
    }
    if (score >= 0) {
      if (path.basename(l).startsWith(query)) score += 10;
      scored.push([score - f.length / 100, f]);
    }
  }
  return scored.sort((a, b) => b[0] - a[0]).map((x) => x[1]);
}

async function openFile(cwd: string, p: string, line?: number): Promise<void> {
  const uri = vscode.Uri.file(path.isAbsolute(p) ? p : path.join(cwd, p));
  const ed = await vscode.window.showTextDocument(uri, { preview: true });
  if (line && line > 0) {
    const pos = new vscode.Position(line - 1, 0);
    ed.selection = new vscode.Selection(pos, pos);
    ed.revealRange(new vscode.Range(pos, pos), vscode.TextEditorRevealType.InCenter);
  }
}

function nonce(): string {
  const c = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
  let s = "";
  for (let i = 0; i < 32; i++) s += c[Math.floor(Math.random() * c.length)];
  return s;
}

// ───────────────────────────── the extension ─────────────────────────────

class Venus implements vscode.WebviewViewProvider {
  private servers = new Map<string, Server>();
  private sidebar: ChatSession | undefined;
  private log: vscode.OutputChannel;
  private status: vscode.StatusBarItem;
  private proposed = new ProposedDocs();
  private diffs = new Map<string, PendingDiff>();
  private fileCache = new Map<string, { at: number; files: string[] }>();
  private lastFocused: ChatSession | undefined;
  readonly trusted = new Set<string>();

  readonly extensionUri: vscode.Uri;

  constructor(private ctx: vscode.ExtensionContext) {
    this.extensionUri = ctx.extensionUri;
    this.log = vscode.window.createOutputChannel("Venus Code");
    this.status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
    this.status.command = "venus.openChat";
    this.status.text = "✦ Venus";
    this.status.tooltip = "Open Venus Code";
    this.status.show();
    ctx.subscriptions.push(
      this.log,
      this.status,
      vscode.workspace.registerTextDocumentContentProvider(PROPOSED, this.proposed),
      vscode.window.onDidChangeActiveTextEditor(() => this.pushContext()),
      vscode.window.onDidChangeTextEditorSelection(() => this.pushContext())
    );
  }

  private pushContext(): void {
    this.sidebar?.pushContext();
    for (const s of this.panels) s.pushContext();
  }

  private panels = new Set<ChatSession>();

  private serverFor(): Server {
    const ed = vscode.window.activeTextEditor;
    const folder = (ed && vscode.workspace.getWorkspaceFolder(ed.document.uri)) ?? vscode.workspace.workspaceFolders?.[0];
    if (!folder) throw new Error("Open a folder first: Venus works on a workspace.");
    const cwd = folder.uri.fsPath;
    let s = this.servers.get(cwd);
    if (!s) {
      s = new Server(cwd, this.log);
      this.servers.set(cwd, s);
    }
    return s;
  }

  resolveWebviewView(view: vscode.WebviewView): void {
    try {
      this.sidebar = new ChatSession(this, view.webview, this.serverFor(), "sidebar");
      this.lastFocused = this.sidebar;
      view.onDidDispose(() => {
        this.sidebar?.dispose();
        this.sidebar = undefined;
      });
      view.onDidChangeVisibility(() => view.visible && (this.lastFocused = this.sidebar));
    } catch (e: any) {
      view.webview.html = `<body style="padding:12px;font-family:var(--vscode-font-family)">${String(e.message)}</body>`;
    }
  }

  openTab(): void {
    const panel = vscode.window.createWebviewPanel("venus.tab", "Venus", vscode.ViewColumn.Beside, { enableScripts: true, retainContextWhenHidden: true });
    panel.iconPath = vscode.Uri.joinPath(this.ctx.extensionUri, "media", "icon.png");
    const s = new ChatSession(this, panel.webview, this.serverFor(), "tab");
    this.panels.add(s);
    this.lastFocused = s;
    panel.onDidChangeViewState(() => panel.active && (this.lastFocused = s));
    panel.onDidDispose(() => {
      s.dispose();
      this.panels.delete(s);
    });
  }

  active(): ChatSession | undefined {
    return this.lastFocused ?? this.sidebar;
  }

  setStatus(s: any): void {
    const cost = `${s.costIsLowerBound ? "≥" : ""}$${(s.costUsd ?? 0).toFixed(s.costUsd < 1 ? 3 : 2)}`;
    const ctx = s.contextFraction != null ? ` · ${Math.round(s.contextFraction * 100)}%` : "";
    this.status.text = `✦ Venus ${cost}${ctx}`;
  }

  async workspaceFiles(cwd: string): Promise<string[]> {
    const c = this.fileCache.get(cwd);
    if (c && Date.now() - c.at < 30000) return c.files;
    const uris = await vscode.workspace.findFiles(
      new vscode.RelativePattern(cwd, "**/*"),
      "{**/node_modules/**,**/.git/**,**/target/**,**/dist/**,**/out/**,**/.venv/**,**/__pycache__/**}",
      5000
    );
    const files = uris.map((u) => path.relative(cwd, u.fsPath)).sort();
    this.fileCache.set(cwd, { at: Date.now(), files });
    return files;
  }

  /** Open each proposed change as a native side-by-side diff (current ↔ proposed). */
  async openDiffs(session: ChatSession, requestId: string, files: any[]): Promise<void> {
    const uris: vscode.Uri[] = [];
    for (const f of files ?? []) {
      const rel = path.relative(session.server.cwd, f.path) || path.basename(f.path);
      const right = vscode.Uri.from({ scheme: PROPOSED, path: `/${requestId}/${rel}`, query: "proposed" });
      this.proposed.set(right, f.proposed ?? "");
      let left: vscode.Uri;
      if (f.original != null && fs.existsSync(f.path)) {
        left = vscode.Uri.file(f.path);
      } else {
        left = vscode.Uri.from({ scheme: PROPOSED, path: `/${requestId}/${rel}`, query: "original" });
        this.proposed.set(left, f.original ?? "");
      }
      const label = f.proposed == null ? "deleted" : f.original == null ? "new file" : "proposed";
      await vscode.commands.executeCommand("vscode.diff", left, right, `${rel} ↔ Venus (${label})`, { preview: false, preserveFocus: true });
      uris.push(right);
    }
    this.diffs.set(requestId, { session, requestId, uris });
    void vscode.commands.executeCommand("setContext", "venus.reviewing", true);
  }

  async closeDiffs(requestId: string): Promise<void> {
    const d = this.diffs.get(requestId);
    if (!d) return;
    this.diffs.delete(requestId);
    const keys = new Set(d.uris.map((u) => u.toString()));
    const tabs = vscode.window.tabGroups.all
      .flatMap((g) => g.tabs)
      .filter((t) => t.input instanceof vscode.TabInputTextDiff && keys.has((t.input as vscode.TabInputTextDiff).modified.toString()));
    if (tabs.length) await vscode.window.tabGroups.close(tabs);
    this.proposed.drop(`${PROPOSED}:/${requestId}/`);
    if (!this.diffs.size) void vscode.commands.executeCommand("setContext", "venus.reviewing", false);
  }

  /** Accept / reject from the diff editor's title bar. */
  async decideFromEditor(decision: "once" | "deny"): Promise<void> {
    const tab = vscode.window.tabGroups.activeTabGroup.activeTab;
    let key: string | undefined;
    if (tab?.input instanceof vscode.TabInputTextDiff) key = tab.input.modified.toString();
    const entry = [...this.diffs.values()].find((d) => d.uris.some((u) => u.toString() === key)) ?? [...this.diffs.values()].pop();
    if (!entry) return;
    let feedback: string | undefined;
    if (decision === "deny") feedback = await vscode.window.showInputBox({ prompt: "What should Venus do instead? (optional)" });
    await entry.session.respondApproval(entry.requestId, decision, feedback);
  }

  dispose(): void {
    for (const s of this.servers.values()) s.rpc?.stop();
  }
}

export function activate(ctx: vscode.ExtensionContext): void {
  const v = new Venus(ctx);
  const focusChat = () => vscode.commands.executeCommand("venus.chat.focus");
  ctx.subscriptions.push(
    vscode.window.registerWebviewViewProvider("venus.chat", v, { webviewOptions: { retainContextWhenHidden: true } }),
    vscode.commands.registerCommand("venus.openChat", focusChat),
    vscode.commands.registerCommand("venus.openTab", () => v.openTab()),
    vscode.commands.registerCommand("venus.newSession", async () => {
      await focusChat();
      v.active()?.post({ type: "clear" });
      await v.active()?.start();
    }),
    vscode.commands.registerCommand("venus.interrupt", async () => {
      const s = v.active();
      if (s?.sessionId) s.post({ type: "requestInterrupt" });
    }),
    vscode.commands.registerCommand("venus.askSelection", async () => {
      await focusChat();
      v.active()?.post({ type: "focusInput" });
    }),
    vscode.commands.registerCommand("venus.setMode", async () => {
      const pick = await vscode.window.showQuickPick(
        [
          { label: "Ask before edits", mode: "default" },
          { label: "Edit automatically", mode: "accept-edits" },
          { label: "Plan mode", mode: "plan" },
        ] as any[],
        { placeHolder: "Permission mode" }
      );
      if (pick) await v.active()?.setMode(pick.mode);
    }),
    vscode.commands.registerCommand("venus.setEffort", async () => {
      await focusChat();
      await v.active()?.pickEffort();
    }),
    vscode.commands.registerCommand("venus.history", async () => {
      await focusChat();
      await v.active()?.pickHistory();
    }),
    vscode.commands.registerCommand("venus.acceptProposal", () => v.decideFromEditor("once")),
    vscode.commands.registerCommand("venus.rejectProposal", () => v.decideFromEditor("deny")),
    vscode.commands.registerCommand("venus.showLog", () => vscode.commands.executeCommand("workbench.action.output.show.Venus Code")),
    { dispose: () => v.dispose() }
  );
}

export function deactivate(): void {
  /* servers are stopped through subscriptions */
}
