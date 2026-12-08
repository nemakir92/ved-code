import * as vscode from "vscode";
import * as path from "path";
import { Notification, VenusRpc } from "./rpc";
import { chatHtml } from "./webview";

const DIFF_SCHEME = "venus-diff";

class DiffDocs implements vscode.TextDocumentContentProvider {
  private docs = new Map<string, string>();
  private emitter = new vscode.EventEmitter<vscode.Uri>();
  onDidChange = this.emitter.event;
  put(id: string, text: string): vscode.Uri {
    this.docs.set(id, text);
    const uri = vscode.Uri.parse(`${DIFF_SCHEME}:/${id}.diff`);
    this.emitter.fire(uri);
    return uri;
  }
  provideTextDocumentContent(uri: vscode.Uri): string {
    return this.docs.get(path.basename(uri.path, ".diff")) ?? "";
  }
}

class VenusController implements vscode.WebviewViewProvider {
  private rpc: VenusRpc | undefined;
  private view: vscode.WebviewView | undefined;
  private sessionId: string | undefined;
  private queue: any[] = [];
  private status: vscode.StatusBarItem;
  private log: vscode.OutputChannel;
  private diffs = new DiffDocs();
  private statusTimer: NodeJS.Timeout | undefined;
  private starting: Promise<void> | undefined;

  constructor(private ctx: vscode.ExtensionContext) {
    this.log = vscode.window.createOutputChannel("Venus Code");
    this.status = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
    this.status.command = "venus.openChat";
    this.status.text = "$(sparkle) Venus";
    this.status.tooltip = "Open Venus Code chat";
    this.status.show();
    ctx.subscriptions.push(this.log, this.status, vscode.workspace.registerTextDocumentContentProvider(DIFF_SCHEME, this.diffs));
  }

  // ───────── webview ─────────

  resolveWebviewView(view: vscode.WebviewView): void {
    this.view = view;
    view.webview.options = { enableScripts: true, localResourceRoots: [] };
    view.webview.html = chatHtml(view.webview.cspSource, nonce());
    view.webview.onDidReceiveMessage((m) => this.fromWebview(m));
    view.onDidDispose(() => (this.view = undefined));
    for (const m of this.queue.splice(0)) view.webview.postMessage(m);
  }

  private post(m: any): void {
    if (this.view) this.view.webview.postMessage(m);
    else this.queue.push(m);
  }

  private async fromWebview(m: any): Promise<void> {
    try {
      switch (m.type) {
        case "ready":
          await this.ensureSession();
          break;
        case "send":
          await this.send(m.text);
          break;
        case "approval":
          await this.rpc?.call("approval/respond", { requestId: m.requestId, decision: m.decision, feedback: m.feedback });
          break;
        case "plan":
          await this.rpc?.call("plan/respond", { requestId: m.requestId, mode: m.mode });
          break;
        case "confirm":
          await this.rpc?.call("confirm/respond", { requestId: m.requestId, yes: m.yes });
          break;
        case "interrupt":
          await this.interrupt();
          break;
        case "openDiff":
          await this.openDiff(m.requestId, m.preview, m.title);
          break;
        case "openFile":
          await this.openFile(m.path, m.line);
          break;
        case "newSession":
          await this.newSession();
          break;
      }
    } catch (e: any) {
      this.post({ type: "error", text: String(e?.message ?? e) });
    }
  }

  // ───────── server & session ─────────

  private workspaceDir(): string | undefined {
    const ed = vscode.window.activeTextEditor;
    const f = ed ? vscode.workspace.getWorkspaceFolder(ed.document.uri) : undefined;
    return (f ?? vscode.workspace.workspaceFolders?.[0])?.uri.fsPath;
  }

  private startServer(cwd: string): VenusRpc {
    const cfg = vscode.workspace.getConfiguration("venus");
    const rpc = new VenusRpc(cfg.get<string>("path") || "venus", cwd);
    rpc.on("log", (s: string) => this.log.append(s));
    rpc.on("notification", (n: Notification) => this.onNotification(n));
    rpc.on("exit", (e: Error) => {
      this.log.appendLine(String(e.message));
      this.post({ type: "status", text: "Venus stopped. Send a message to restart." });
      this.rpc = undefined;
      this.sessionId = undefined;
    });
    rpc.start();
    return rpc;
  }

  ensureSession(): Promise<void> {
    if (this.rpc?.running && this.sessionId) return Promise.resolve();
    if (!this.starting) {
      this.starting = this.createSession(false).finally(() => (this.starting = undefined));
    }
    return this.starting;
  }

  private async createSession(trust: boolean, resume?: string): Promise<void> {
    const cwd = this.workspaceDir();
    if (!cwd) throw new Error("Open a folder first: Venus works on a workspace.");
    if (!this.rpc?.running) {
      this.rpc = this.startServer(cwd);
      await this.rpc.call("initialize", { clientInfo: { name: "vscode", version: vscode.version } });
    }
    const cfg = vscode.workspace.getConfiguration("venus");
    const params: any = { cwd, permissionMode: cfg.get<string>("permissionMode") || "default", trustProject: trust };
    const model = cfg.get<string>("model");
    if (model) params.model = model;
    if (resume) params.resume = resume;
    const s = await this.rpc.call("session/create", params);
    this.sessionId = s.sessionId;
    this.post({ type: "session", info: s });
    for (const w of s.warnings ?? []) this.post({ type: "notice", text: w });
    if (s.projectSettingsUntrusted && !trust) {
      const pick = await vscode.window.showWarningMessage(
        "This project has .venus/settings.json (hooks, MCP servers, allow-rules). It is ignored until you trust it.",
        "Review settings",
        "Trust and restart session"
      );
      if (pick === "Review settings") {
        const f = vscode.Uri.file(path.join(cwd, ".venus", "settings.json"));
        await vscode.window.showTextDocument(f);
      } else if (pick === "Trust and restart session") {
        await this.rpc.call("session/close", { sessionId: this.sessionId }).catch(() => undefined);
        await this.createSession(true);
      }
    }
  }

  async newSession(): Promise<void> {
    if (this.rpc && this.sessionId) await this.rpc.call("session/close", { sessionId: this.sessionId }).catch(() => undefined);
    this.sessionId = undefined;
    this.post({ type: "clear" });
    await this.ensureSession();
  }

  async send(text: string): Promise<void> {
    await this.ensureSession();
    this.post({ type: "user", text });
    await this.rpc!.call("session/send", { sessionId: this.sessionId, text });
  }

  async interrupt(): Promise<void> {
    if (this.rpc && this.sessionId) await this.rpc.call("session/interrupt", { sessionId: this.sessionId });
  }

  async setMode(): Promise<void> {
    await this.ensureSession();
    const mode = await vscode.window.showQuickPick(["default", "accept-edits", "plan"], { placeHolder: "Permission mode for this session" });
    if (mode) {
      await this.rpc!.call("session/setMode", { sessionId: this.sessionId, mode });
      this.post({ type: "notice", text: `Permission mode: ${mode}` });
    }
  }

  async askSelection(): Promise<void> {
    const ed = vscode.window.activeTextEditor;
    if (!ed || ed.selection.isEmpty) return;
    const q = await vscode.window.showInputBox({ prompt: "Ask Venus about the selection", placeHolder: "e.g. why does this fail for empty input?" });
    if (!q) return;
    const rel = vscode.workspace.asRelativePath(ed.document.uri);
    const a = ed.selection.start.line + 1;
    const b = ed.selection.end.line + 1;
    const code = ed.document.getText(ed.selection);
    await vscode.commands.executeCommand("venus.chat.focus");
    await this.send(`${q}\n\nIn \`${rel}\` lines ${a}-${b}:\n\`\`\`${ed.document.languageId}\n${code}\n\`\`\``);
  }

  // ───────── server → UI ─────────

  private onNotification(n: Notification): void {
    const p = n.params ?? {};
    if (p.sessionId && this.sessionId && p.sessionId !== this.sessionId) return;
    switch (n.method) {
      case "session/event": {
        const e = p.event;
        this.post({ type: "event", event: e });
        if (e.type === "usage" || e.type === "done") this.refreshStatus();
        break;
      }
      case "session/output":
        this.post({ type: "output", text: p.text });
        break;
      case "approval/request":
        this.post({ type: "approval", req: p });
        if (!this.view?.visible) {
          vscode.window
            .showInformationMessage(`Venus wants to run ${p.tool}: ${p.summary}`, "Show")
            .then((x) => x && vscode.commands.executeCommand("venus.chat.focus"));
        }
        break;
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
      if (!this.rpc || !this.sessionId) return;
      try {
        const s = await this.rpc.call("session/status", { sessionId: this.sessionId });
        const cost = `${s.costIsLowerBound ? "≥" : ""}$${(s.costUsd ?? 0).toFixed(s.costUsd < 1 ? 3 : 2)}`;
        const ctx = s.contextFraction != null ? ` · ctx ${Math.round(s.contextFraction * 100)}%` : "";
        this.status.text = `$(sparkle) Venus ${cost}${ctx}`;
        this.post({ type: "stats", stats: s });
      } catch {
        /* ignore */
      }
    }, 400);
  }

  private async openDiff(id: string, preview: string, title: string): Promise<void> {
    const uri = this.diffs.put(id, preview);
    const doc = await vscode.workspace.openTextDocument(uri);
    await vscode.languages.setTextDocumentLanguage(doc, "diff");
    await vscode.window.showTextDocument(doc, { preview: true, viewColumn: vscode.ViewColumn.Beside });
    void title;
  }

  private async openFile(p: string, line?: number): Promise<void> {
    const cwd = this.workspaceDir() ?? "";
    const uri = vscode.Uri.file(path.isAbsolute(p) ? p : path.join(cwd, p));
    const ed = await vscode.window.showTextDocument(uri, { preview: true });
    if (line && line > 0) {
      const pos = new vscode.Position(line - 1, 0);
      ed.selection = new vscode.Selection(pos, pos);
      ed.revealRange(new vscode.Range(pos, pos), vscode.TextEditorRevealType.InCenter);
    }
  }

  dispose(): void {
    this.rpc?.stop();
  }
}

function nonce(): string {
  const c = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
  let s = "";
  for (let i = 0; i < 32; i++) s += c[Math.floor(Math.random() * c.length)];
  return s;
}

export function activate(ctx: vscode.ExtensionContext): void {
  const c = new VenusController(ctx);
  ctx.subscriptions.push(
    vscode.window.registerWebviewViewProvider("venus.chat", c, { webviewOptions: { retainContextWhenHidden: true } }),
    vscode.commands.registerCommand("venus.openChat", () => vscode.commands.executeCommand("venus.chat.focus")),
    vscode.commands.registerCommand("venus.askSelection", () => c.askSelection()),
    vscode.commands.registerCommand("venus.newSession", () => c.newSession()),
    vscode.commands.registerCommand("venus.interrupt", () => c.interrupt()),
    vscode.commands.registerCommand("venus.setMode", () => c.setMode()),
    vscode.commands.registerCommand("venus.showLog", () => vscode.commands.executeCommand("workbench.action.output.show.Venus Code")),
    { dispose: () => c.dispose() }
  );
}

export function deactivate(): void {
  /* the controller is disposed through subscriptions */
}
