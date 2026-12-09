import { createInterface } from "node:readline";
import type { Readable, Writable } from "node:stream";

import {
  ErrorCodes,
  PROTOCOL_VERSION,
  type BeforeChainParams,
  type Chain,
  type CheckPredicateParams,
  type Event,
  type EventName,
  type HookDecision,
  type InitializeParams,
  type InitializeResult,
  type JsonRpcId,
  type LogLevel,
  type NoticeLevel,
  type Observation,
  type PredicateResult,
  type PredicateSpec,
  type RunCommandParams,
  type RunToolParams,
  type SideEffect,
  type StepKind,
  type ToolOutput,
  type ToolSpec,
} from "./types.js";

// ------------------------------------------------------------ definitions

/** Handed to every handler. */
export interface PluginContext {
  /** Absolute workspace root (also the plugin's cwd). */
  readonly workspace: string;
  /** Per-plugin settings the host sent in `initialize` (`{}` if none). */
  readonly config: Record<string, unknown>;
  /** The host's name and version, if it sent them. */
  readonly host: { name: string; version: string } | undefined;
  /** Write to the plugin log (`.prometheus/logs/plugins/<name>.log`). */
  log(level: LogLevel, message: string): void;
  /** Show a one-line notice in the Prometheus UI. */
  notice(message: string, level?: NoticeLevel): void;
}

/** Accepted spellings of a side-effect class. */
export type SideEffectInput = SideEffect | "read_only" | "readOnly" | "read-only";

export type ToolResult = string | { output: string; exitCode?: number | null; exit_code?: number | null };

export interface ToolDefinition<A extends Record<string, unknown> = Record<string, any>> {
  /** One line for the system prompt. */
  description: string;
  /**
   * What running the tool can change. Default `compensable` (mutating, so a
   * step using it needs an `expect`). Use `readonly` for tools that only look.
   */
  sideEffect?: SideEffectInput;
  /** Return the output to the model like a `read` (and make `expect` optional). */
  observe?: boolean;
  /** JSON schema of the step's extra fields (the tool's args). */
  args?: Record<string, unknown>;
  run(args: A, ctx: PluginContext & { tool: string }): ToolResult | Promise<ToolResult>;
}

export type PredicateCheck = boolean | { passed: boolean; expected?: string; got?: string };

export interface PredicateDefinition<T = any> {
  description: string;
  /** Step kinds the predicate makes sense for; omit for all. */
  appliesTo?: StepKind[];
  /** `arg` is whatever the model wrote: `"expect": {"<name>": arg}`. */
  check(arg: T, observation: Observation, ctx: PluginContext): PredicateCheck | Promise<PredicateCheck>;
}

export type CommandHandler = (args: string, ctx: PluginContext) => string | void | Promise<string | void>;
export type CommandDefinition = CommandHandler | { description?: string; run: CommandHandler };

export interface PluginDefinition {
  name: string;
  version?: string;
  /** Text appended to the agent's (cached) system prompt. */
  systemPrompt?: string | ((ctx: PluginContext) => string | undefined);
  tools?: Record<string, ToolDefinition<any>>;
  predicates?: Record<string, PredicateDefinition<any>>;
  /** Slash commands, e.g. `{ deploy: { description, run } }` for `/deploy`. */
  commands?: Record<string, CommandDefinition>;
  /** Event names `onEvent` receives. Default: all (`["*"]`) when `onEvent` is set. */
  events?: (EventName | "*")[];
  onEvent?(event: Event, ctx: PluginContext): void | Promise<void>;
  /** Inspect, rewrite or block a chain before it runs. Return nothing to continue. */
  beforeChain?(chain: Chain, ctx: PluginContext): HookDecision | void | Promise<HookDecision | void>;
  /** If true, a crash or timeout in `beforeChain` blocks chains instead of letting them through. */
  failClosed?: boolean;
  /** Called after the handshake, before any other request. */
  onInitialize?(ctx: PluginContext): void | Promise<void>;
  /** Called when the host shuts the plugin down. */
  onShutdown?(ctx: PluginContext): void | Promise<void>;
}

// ---------------------------------------------------------------- helpers

/** `beforeChain` result: let the chain run. */
export const proceed = (): HookDecision => ({ decision: "continue" });
/** `beforeChain` result: refuse the chain; `reason` goes back to the model. */
export const block = (reason: string): HookDecision => ({ decision: "block", reason });
/** `beforeChain` result: run this chain instead. */
export const replace = (chain: Chain): HookDecision => ({ decision: "replace", chain });

/** A handler error that becomes a JSON-RPC error with this code. */
export class RpcError extends Error {
  constructor(
    public readonly code: number,
    message: string,
    public readonly data?: unknown,
  ) {
    super(message);
    this.name = "RpcError";
  }
}

export function normalizeSideEffect(s: SideEffectInput | undefined): SideEffect {
  if (s === undefined) return "compensable";
  const k = String(s).toLowerCase().replace(/[-_]/g, "");
  if (k === "readonly" || k === "reversible" || k === "compensable" || k === "irreversible") return k;
  throw new Error(`unknown sideEffect "${s}"`);
}

function toolSpecs(def: PluginDefinition): ToolSpec[] {
  return Object.entries(def.tools ?? {}).map(([name, t]) => ({
    name,
    description: t.description,
    args_schema: t.args ?? { type: "object" },
    side_effect: normalizeSideEffect(t.sideEffect),
    observe: t.observe ?? false,
  }));
}

function predicateSpecs(def: PluginDefinition): PredicateSpec[] {
  return Object.entries(def.predicates ?? {}).map(([name, p]) => ({
    name,
    description: p.description,
    applies_to: p.appliesTo ?? [],
  }));
}

function describeArg(name: string, arg: unknown): string {
  if (arg === true) return name;
  return `${name} ${JSON.stringify(arg)}`;
}

// ----------------------------------------------------------------- server

type Send = (message: object) => void;

/**
 * Transport-independent protocol handler. `handle()` takes one parsed
 * JSON-RPC message and resolves to the response to send (or `undefined` for
 * notifications). `runPlugin` wires it to streams.
 */
export class PluginServer {
  private ctx: PluginContext;
  private initialized = false;

  constructor(
    readonly definition: PluginDefinition,
    private readonly send: Send,
  ) {
    for (const t of Object.values(definition.tools ?? {})) normalizeSideEffect(t.sideEffect);
    this.ctx = this.makeContext({ protocol: PROTOCOL_VERSION, workspace: process.cwd(), config: {} });
  }

  get context(): PluginContext {
    return this.ctx;
  }

  private makeContext(p: InitializeParams): PluginContext {
    const send = this.send;
    return {
      workspace: p.workspace,
      config: p.config ?? {},
      host: p.host,
      log(level, message) {
        send({ jsonrpc: "2.0", method: "log", params: { level, message } });
      },
      notice(message, level = "info") {
        send({ jsonrpc: "2.0", method: "notice", params: { level, message } });
      },
    };
  }

  async handle(msg: unknown): Promise<object | undefined> {
    if (typeof msg !== "object" || msg === null || Array.isArray(msg)) {
      return errorResponse(null, ErrorCodes.InvalidRequest, "expected a JSON-RPC object");
    }
    const m = msg as { id?: JsonRpcId | null; method?: unknown; params?: unknown };
    const isRequest = m.id !== undefined && m.id !== null;
    if (typeof m.method !== "string") {
      // A response to something we never sent: ignore it.
      if ("result" in m || "error" in m) return undefined;
      return errorResponse(m.id ?? null, ErrorCodes.InvalidRequest, "missing method");
    }
    try {
      const result = await this.dispatch(m.method, m.params ?? {}, isRequest);
      return isRequest ? { jsonrpc: "2.0", id: m.id, result: result ?? null } : undefined;
    } catch (e) {
      if (!isRequest) {
        this.ctx.log("error", `${m.method} failed: ${errText(e)}`);
        return undefined;
      }
      if (e instanceof RpcError) return errorResponse(m.id!, e.code, e.message, e.data);
      const stack = e instanceof Error ? e.stack : undefined;
      return errorResponse(m.id!, ErrorCodes.HandlerError, errText(e), stack ? { stack } : undefined);
    }
  }

  private async dispatch(method: string, params: any, isRequest: boolean): Promise<unknown> {
    const def = this.definition;
    switch (method) {
      case "initialize":
        return this.initialize(params as InitializeParams);
      case "event": {
        const event = (params as { event: Event }).event;
        if (def.onEvent && event) await def.onEvent(event, this.ctx);
        return null;
      }
      case "before_chain": {
        if (!def.beforeChain) throw new RpcError(ErrorCodes.MethodNotFound, "plugin has no before_chain hook");
        const d = await def.beforeChain((params as BeforeChainParams).chain, this.ctx);
        return d ?? proceed();
      }
      case "run_tool": {
        const p = params as RunToolParams;
        const tool = def.tools?.[p.tool];
        if (!tool) throw new RpcError(ErrorCodes.InvalidParams, `unknown tool "${p.tool}"`);
        const out = await tool.run(p.args ?? {}, { ...this.ctx, tool: p.tool });
        return normalizeToolResult(out);
      }
      case "check_predicate": {
        const p = params as CheckPredicateParams;
        const pred = def.predicates?.[p.name];
        if (!pred) throw new RpcError(ErrorCodes.InvalidParams, `unknown predicate "${p.name}"`);
        const r = await pred.check(p.arg, p.observation, this.ctx);
        return normalizePredicate(p.name, p.arg, r);
      }
      case "run_command": {
        const p = params as RunCommandParams;
        const cmd = def.commands?.[p.name];
        if (!cmd) throw new RpcError(ErrorCodes.InvalidParams, `unknown command "${p.name}"`);
        const run = typeof cmd === "function" ? cmd : cmd.run;
        const output = await run(p.args ?? "", this.ctx);
        return { output: output ?? "" };
      }
      case "shutdown":
        await def.onShutdown?.(this.ctx);
        return null;
      default:
        if (isRequest) throw new RpcError(ErrorCodes.MethodNotFound, `unknown method "${method}"`);
        return null;
    }
  }

  private async initialize(params: InitializeParams): Promise<InitializeResult> {
    const def = this.definition;
    this.ctx = this.makeContext({
      protocol: params.protocol,
      workspace: params.workspace ?? process.cwd(),
      config: (params.config ?? {}) as Record<string, unknown>,
      ...(params.host ? { host: params.host } : {}),
    });
    this.initialized = true;
    await def.onInitialize?.(this.ctx);
    const systemPrompt = typeof def.systemPrompt === "function" ? def.systemPrompt(this.ctx) : def.systemPrompt;
    const commands = Object.entries(def.commands ?? {}).map(([name, c]) => ({
      name,
      description: typeof c === "function" ? "" : (c.description ?? ""),
    }));
    return {
      name: def.name,
      ...(def.version !== undefined ? { version: def.version } : {}),
      protocol: PROTOCOL_VERSION,
      tools: toolSpecs(def),
      predicates: predicateSpecs(def),
      commands,
      ...(systemPrompt ? { system_prompt: systemPrompt } : {}),
      events: def.events ?? (def.onEvent ? ["*"] : []),
      hooks: def.beforeChain ? ["before_chain"] : [],
      fail_closed: def.failClosed ?? false,
    };
  }

  /** True once `initialize` has been handled. */
  get isInitialized(): boolean {
    return this.initialized;
  }
}

function normalizeToolResult(out: ToolResult | undefined | null): ToolOutput {
  if (out === undefined || out === null) return { output: "" };
  if (typeof out === "string") return { output: out };
  const exit = out.exit_code ?? out.exitCode;
  return exit === undefined || exit === null ? { output: String(out.output ?? "") } : { output: String(out.output ?? ""), exit_code: exit };
}

function normalizePredicate(name: string, arg: unknown, r: PredicateCheck): PredicateResult {
  if (typeof r === "boolean") return { name, expected: describeArg(name, arg), got: "", passed: r };
  return { name, expected: r.expected ?? describeArg(name, arg), got: r.got ?? "", passed: Boolean(r.passed) };
}

function errorResponse(id: JsonRpcId | null, code: number, message: string, data?: unknown): object {
  return { jsonrpc: "2.0", id, error: data === undefined ? { code, message } : { code, message, data } };
}

function errText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

// -------------------------------------------------------------- transport

export interface RunOptions {
  input?: Readable;
  output?: Writable;
  /** Exit the process when input ends (default: true when using process stdio). */
  exitOnEnd?: boolean;
  /**
   * Route `console.log/info/debug` to stderr so stray logging cannot corrupt
   * the protocol stream (default: true when using process stdout).
   */
  redirectConsole?: boolean;
}

export interface PluginRuntime {
  readonly server: PluginServer;
  /** Resolves when the input stream ends and in-flight requests are answered. */
  readonly done: Promise<void>;
}

/**
 * Run a plugin over newline-delimited JSON-RPC on the given streams
 * (default: process stdin/stdout). Requests are handled concurrently;
 * responses are written as they complete.
 */
export function runPlugin(definition: PluginDefinition, options: RunOptions = {}): PluginRuntime {
  const input = options.input ?? process.stdin;
  const output = options.output ?? process.stdout;
  const usingStdout = output === process.stdout;
  if (options.redirectConsole ?? usingStdout) redirectConsole();

  const write = (message: object) => {
    output.write(JSON.stringify(message) + "\n");
  };
  const server = new PluginServer(definition, write);
  const inflight = new Set<Promise<void>>();

  const rl = createInterface({ input, crlfDelay: Infinity, terminal: false });
  rl.on("line", (line) => {
    const text = line.trim();
    if (!text) return;
    let msg: unknown;
    try {
      msg = JSON.parse(text);
    } catch (e) {
      write(errorResponse(null, ErrorCodes.ParseError, `invalid JSON: ${errText(e)}`));
      return;
    }
    const p = server.handle(msg).then(
      (resp) => {
        if (resp) write(resp);
      },
      (e) => server.context.log("error", `unhandled: ${errText(e)}`),
    );
    inflight.add(p);
    void p.finally(() => inflight.delete(p));
  });

  const done = new Promise<void>((resolve) => {
    rl.on("close", () => {
      void Promise.allSettled([...inflight]).then(() => {
        if (options.exitOnEnd ?? input === process.stdin) {
          // Let stdout drain before exiting.
          output.write("", () => process.exit(0));
        }
        resolve();
      });
    });
  });
  return { server, done };
}

/**
 * Define a plugin and start serving it on stdin/stdout. Call it once at the
 * top level of the plugin's entry file.
 *
 * ```ts
 * import { definePlugin } from "@prometheus-agent/sdk";
 * definePlugin({
 *   name: "hello",
 *   tools: { hello: { description: "Say hello", sideEffect: "readonly", observe: true, run: () => "hi" } },
 * });
 * ```
 */
export function definePlugin(definition: PluginDefinition): PluginRuntime {
  return runPlugin(definition);
}

let consoleRedirected = false;
function redirectConsole(): void {
  if (consoleRedirected) return;
  consoleRedirected = true;
  const toErr = (...args: unknown[]) => console.error(...args);
  console.log = toErr;
  console.info = toErr;
  console.debug = toErr;
}
