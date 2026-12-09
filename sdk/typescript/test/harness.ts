import { PassThrough } from "node:stream";
import { createInterface } from "node:readline";

import { runPlugin, type PluginDefinition } from "../src/index.js";

/** Drives a plugin over in-memory streams, like the host would. */
export class Harness {
  readonly input = new PassThrough();
  readonly output = new PassThrough();
  readonly notifications: any[] = [];
  readonly done: Promise<void>;
  private nextId = 1;
  private waiting = new Map<number | string | null, (msg: any) => void>();
  private orphans: any[] = [];

  constructor(def: PluginDefinition) {
    const rt = runPlugin(def, { input: this.input, output: this.output, exitOnEnd: false, redirectConsole: false });
    this.done = rt.done;
    const rl = createInterface({ input: this.output, crlfDelay: Infinity });
    rl.on("line", (line) => {
      const msg = JSON.parse(line);
      if (msg.method) {
        this.notifications.push(msg);
        return;
      }
      const w = this.waiting.get(msg.id);
      if (w) {
        this.waiting.delete(msg.id);
        w(msg);
      } else {
        this.orphans.push(msg);
      }
    });
  }

  /** Send a request; resolve with the whole response message. */
  raw(method: string, params?: unknown): Promise<any> {
    const id = this.nextId++;
    const p = new Promise<any>((resolve) => this.waiting.set(id, resolve));
    this.input.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    return p;
  }

  /** Send a request; resolve with its result or reject with its error. */
  async call(method: string, params?: unknown): Promise<any> {
    const r = await this.raw(method, params);
    if (r.error) throw Object.assign(new Error(r.error.message), { code: r.error.code });
    return r.result;
  }

  notify(method: string, params?: unknown): void {
    this.input.write(JSON.stringify({ jsonrpc: "2.0", method, params }) + "\n");
  }

  sendLine(line: string): Promise<any> {
    const p = new Promise<any>((resolve) => this.waiting.set(null, resolve));
    this.input.write(line + "\n");
    return p;
  }

  initialize(config: Record<string, unknown> = {}): Promise<any> {
    return this.call("initialize", { protocol: 1, workspace: "/ws", config, host: { name: "test", version: "0" } });
  }

  async close(): Promise<void> {
    this.input.end();
    await this.done;
  }
}

export const tick = () => new Promise((r) => setTimeout(r, 10));
