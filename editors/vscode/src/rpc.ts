// JSON-RPC client for `venus serve --stdio`: one JSON message per line in each direction.
// Kept free of the vscode API so it can be tested with plain Node.

import { ChildProcessWithoutNullStreams, spawn } from "child_process";
import { EventEmitter } from "events";

export interface Notification {
  method: string;
  params: any;
}

export class VenusRpc extends EventEmitter {
  private proc: ChildProcessWithoutNullStreams | undefined;
  private nextId = 1;
  private pending = new Map<number, { resolve: (v: any) => void; reject: (e: Error) => void }>();
  private buf = "";

  constructor(private bin: string, private cwd: string, private env: NodeJS.ProcessEnv = process.env) {
    super();
  }

  start(): void {
    this.proc = spawn(this.bin, ["serve", "--stdio"], { cwd: this.cwd, env: this.env });
    this.proc.stdout.setEncoding("utf8");
    this.proc.stdout.on("data", (chunk: string) => this.onData(chunk));
    this.proc.stderr.setEncoding("utf8");
    this.proc.stderr.on("data", (s: string) => this.emit("log", s));
    this.proc.on("error", (e) => this.fail(e));
    this.proc.on("exit", (code) => this.fail(new Error(`venus serve exited (${code ?? "signal"})`)));
  }

  get running(): boolean {
    return !!this.proc && this.proc.exitCode === null && !this.proc.killed;
  }

  private fail(e: Error): void {
    for (const p of this.pending.values()) p.reject(e);
    this.pending.clear();
    this.proc = undefined;
    this.emit("exit", e);
  }

  private onData(chunk: string): void {
    this.buf += chunk;
    let i: number;
    while ((i = this.buf.indexOf("\n")) >= 0) {
      const line = this.buf.slice(0, i).trim();
      this.buf = this.buf.slice(i + 1);
      if (!line) continue;
      let msg: any;
      try {
        msg = JSON.parse(line);
      } catch {
        this.emit("log", `bad message: ${line}\n`);
        continue;
      }
      if (msg.id !== undefined && msg.id !== null && (msg.result !== undefined || msg.error !== undefined)) {
        const p = this.pending.get(msg.id);
        if (p) {
          this.pending.delete(msg.id);
          if (msg.error) p.reject(Object.assign(new Error(msg.error.message), { data: msg.error.data }));
          else p.resolve(msg.result);
        }
      } else if (msg.method) {
        this.emit("notification", { method: msg.method, params: msg.params } as Notification);
      }
    }
  }

  call<T = any>(method: string, params: any = {}): Promise<T> {
    if (!this.proc) return Promise.reject(new Error("venus serve is not running"));
    const id = this.nextId++;
    const p = new Promise<T>((resolve, reject) => this.pending.set(id, { resolve, reject }));
    this.proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    return p;
  }

  stop(): void {
    if (!this.proc) return;
    try {
      this.proc.stdin.write(JSON.stringify({ jsonrpc: "2.0", id: this.nextId++, method: "shutdown" }) + "\n");
    } catch {
      /* already gone */
    }
    const p = this.proc;
    setTimeout(() => p.kill(), 3000);
  }
}
