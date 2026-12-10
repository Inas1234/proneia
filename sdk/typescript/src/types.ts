/**
 * TypeScript mirrors of the JSON shapes in the `prometheus-protocol` Rust
 * crate (serde's wire format), plus the plugin protocol's method params and
 * results. Field names stay snake_case because that is what goes over the wire.
 */

// ---------------------------------------------------------------- chains

/** `StepKind`: what kind of action a step is. */
export type StepKind = "read" | "shell" | "edit" | "write" | "finish" | "custom";

/** `SideEffect`: decides what may run inside a multi-step chain. */
export type SideEffect = "readonly" | "reversible" | "compensable" | "irreversible";

export type StrOrList = string | string[];

/** `true`/`false` for the step's own path, or a path that must exist. */
export type FileExists = boolean | string;

export interface TestsExpect {
  pass?: string[];
  fail?: string[];
}

/**
 * `Expect`: predicates that must all hold for a step to pass. Custom
 * predicates registered by plugins appear as extra keys.
 */
export interface Expect {
  exit?: number;
  exit_nonzero?: boolean;
  contains?: StrOrList;
  not_contains?: StrOrList;
  matches?: string;
  tests?: TestsExpect;
  applied?: number;
  file_exists?: FileExists;
  max_lines_changed?: number;
  [customPredicate: string]: unknown;
}

/** 1-based inclusive range. The host always sends the `"start-end"` form. */
export type LineRange = string | [number, number] | { start: number; end: number };

interface StepBase {
  /** Short id, unique within the chain. */
  id: string;
  expect?: Expect | null;
}

export interface ReadStep extends StepBase {
  do: "read";
  path: string;
  lines?: LineRange;
}

export interface ShellStep extends StepBase {
  do: "shell";
  cmd: string;
  observe?: boolean;
  timeout_secs?: number;
}

export interface EditStep extends StepBase {
  do: "edit";
  path: string;
  find: string;
  replace: string;
}

/** One find/replace pair of a multi-edit; `all` replaces every match. */
export interface EditPair {
  find: string;
  replace: string;
  all?: boolean;
}

/** Several pairs applied in order to one file, all or none. */
export interface MultiEditStep extends StepBase {
  do: "edit";
  path: string;
  edits: EditPair[];
}

export interface WriteStep extends StepBase {
  do: "write";
  path: string;
  content: string;
}

export interface FinishStep extends StepBase {
  do: "finish";
  summary?: string;
}

/** A step of a type registered by an extension; its extra fields are the tool's args. */
export interface CustomStep extends StepBase {
  do: string;
  [arg: string]: unknown;
}

export type BuiltinStep = ReadStep | ShellStep | EditStep | MultiEditStep | WriteStep | FinishStep;
export type Step = BuiltinStep | CustomStep;

/** One turn's worth of work. */
export interface Chain {
  note?: string;
  atomic?: boolean;
  steps: Step[];
}

// ---------------------------------------------------------- expectations

/** `PredicateResult`: outcome of one predicate. */
export interface PredicateResult {
  name: string;
  /** Human form of the expectation, e.g. `exit 0`. */
  expected: string;
  /** What actually happened. Empty when it passed trivially. */
  got: string;
  passed: boolean;
}

/** `Observation`: everything a predicate may look at for one finished step. */
export interface Observation {
  kind: StepKind;
  /** Full, untruncated output (file content for `read`). */
  output: string;
  exit_code: number | null;
  /** Matches of `find` (edit). */
  applied: number | null;
  /** Lines added + removed by an edit/write. */
  lines_changed: number | null;
  /** Workspace root; relative paths resolve against it. */
  workspace: string;
  /** The step's own path, if it has one. */
  path: string | null;
  junit_reports: string[];
}

// ------------------------------------------------------------ extensions

/** `ToolSpec`: a custom step type, usable as `{"do": "<name>", ...}`. */
export interface ToolSpec {
  name: string;
  description: string;
  /** JSON schema of the step's extra fields. */
  args_schema: unknown;
  side_effect: SideEffect;
  /** If true, the output is returned to the model like a `read`. */
  observe: boolean;
}

/** `PredicateSpec`: a custom predicate, usable as `"expect": {"<name>": <arg>}`. */
export interface PredicateSpec {
  name: string;
  description: string;
  /** Step kinds it applies to; empty means all. */
  applies_to: StepKind[];
}

/** `ToolOutput`: what a custom tool returns. */
export interface ToolOutput {
  output: string;
  exit_code?: number | null;
}

/** `HookDecision`: what `before_chain` decides. */
export type HookDecision =
  | { decision: "continue" }
  | { decision: "replace"; chain: Chain }
  | { decision: "block"; reason: string };

// ---------------------------------------------------------------- events

export type CheckpointId = string;
export type NoticeLevel = "info" | "warn";

export interface Usage {
  input_tokens: number;
  cached_input_tokens: number;
  cache_write_tokens: number;
  output_tokens: number;
  cost_usd: number | null;
}

export interface SessionStats {
  turns: number;
  chains: number;
  clean_chains: number;
  surprise_chains: number;
  steps_run: number;
  turns_saved: number;
  input_tokens: number;
  cached_input_tokens: number;
  output_tokens: number;
  cost_usd: number | null;
  wall_ms: number;
  max_chain_len: number;
}

export type StepStatus = "pending" | "running" | "passed" | "observed" | "surprised" | "skipped" | "rolled_back";

export interface StepOutput {
  shown: string;
  total_lines: number;
  truncated: boolean;
  log_path: string | null;
  exit_code: number | null;
}

export interface StepReport {
  id: string;
  kind: StepKind;
  verb: string;
  summary: string;
  status: StepStatus;
  predicates: PredicateResult[];
  duration_ms: number;
  checkpoint: CheckpointId | null;
  output: StepOutput | null;
}

export type ChainOutcome =
  | { type: "clean" }
  | { type: "surprise"; step_id: string; workspace: string }
  | { type: "rejected"; errors: string[] }
  | { type: "finished"; summary: string; checks_passed: boolean }
  | { type: "declined"; reason: string };

export interface ChainReport {
  chain_id: string;
  note: string;
  atomic: boolean;
  steps: StepReport[];
  outcome: ChainOutcome;
  duration_ms: number;
  model_text: string;
}

/** `Event`: the agent's event stream, tagged by `event`. */
export type Event =
  | { event: "session_started"; session_id: string; model: string; cwd: string; max_chain_len: number }
  | { event: "user_message"; text: string }
  | { event: "turn_started"; turn: number }
  | { event: "model_text_delta"; text: string }
  | { event: "model_thinking_delta"; text: string }
  | { event: "turn_finished"; turn: number; usage: Usage; latency_ms: number }
  | { event: "assistant_text"; text: string }
  | { event: "chain_parsed"; chain_id: string; chain: Chain }
  | { event: "chain_step_parsed"; chain_id: string; step: Step }
  | { event: "chain_rejected"; chain_id: string; errors: string[] }
  | { event: "approval_requested"; request_id: string; chain_id: string; reason: string }
  | { event: "approval_resolved"; request_id: string; approved: boolean }
  | { event: "step_started"; chain_id: string; step_id: string; summary: string }
  | { event: "step_output_delta"; chain_id: string; step_id: string; text: string }
  | { event: "checkpointed"; chain_id: string; step_id: string; checkpoint: CheckpointId }
  | { event: "step_finished"; chain_id: string; report: StepReport }
  | { event: "surprise"; chain_id: string; step_id: string; expected: string; got: string }
  | { event: "rolled_back"; chain_id: string; to: CheckpointId; description: string }
  | { event: "chain_finished"; report: ChainReport }
  | { event: "chain_length_adjusted"; from: number; to: number; clean_rate: number }
  | { event: "note_added"; line: string }
  | { event: "context_masked"; entries: number; tokens_freed: number }
  | { event: "stats_updated"; stats: SessionStats }
  | { event: "task_finished"; summary: string; stats: SessionStats }
  | { event: "notice"; level: NoticeLevel; message: string }
  | { event: "error"; message: string };

export type EventName = Event["event"];

/** Narrow an `Event` by its name: `EventOf<"chain_finished">`. */
export type EventOf<N extends EventName> = Extract<Event, { event: N }>;

// -------------------------------------------------------- plugin protocol

/** Protocol version this SDK speaks. */
export const PROTOCOL_VERSION = 1;

export interface InitializeParams {
  protocol: number;
  workspace: string;
  /** Per-plugin settings from the host; `{}` if none. */
  config: Record<string, unknown>;
  host?: { name: string; version: string };
}

export interface CommandSpec {
  name: string;
  description: string;
}

export interface InitializeResult {
  name: string;
  version?: string;
  protocol: number;
  tools: ToolSpec[];
  predicates: PredicateSpec[];
  commands: (string | CommandSpec)[];
  system_prompt?: string;
  /** Event names to receive; `["*"]` for all. */
  events: string[];
  /** Hooks this plugin implements, e.g. `["before_chain"]`. */
  hooks: string[];
  /** If true, a failed `before_chain` blocks the chain instead of continuing. */
  fail_closed: boolean;
}

export interface EventParams {
  event: Event;
}

export interface BeforeChainParams {
  chain: Chain;
}

export interface RunToolParams {
  tool: string;
  args: Record<string, unknown>;
  workspace: string;
}

export interface CheckPredicateParams {
  name: string;
  arg: unknown;
  observation: Observation;
}

export interface RunCommandParams {
  name: string;
  /** Everything after the command name, as typed. */
  args: string;
}

export type LogLevel = "trace" | "debug" | "info" | "warn" | "error";

export interface LogParams {
  level: LogLevel;
  message: string;
}

export interface NoticeParams {
  level: NoticeLevel;
  message: string;
}

// ---------------------------------------------------------- JSON-RPC 2.0

export type JsonRpcId = number | string;

export interface JsonRpcRequest<P = unknown> {
  jsonrpc: "2.0";
  id: JsonRpcId;
  method: string;
  params?: P;
}

export interface JsonRpcNotification<P = unknown> {
  jsonrpc: "2.0";
  method: string;
  params?: P;
}

export interface JsonRpcError {
  code: number;
  message: string;
  data?: unknown;
}

export type JsonRpcResponse<R = unknown> =
  | { jsonrpc: "2.0"; id: JsonRpcId | null; result: R }
  | { jsonrpc: "2.0"; id: JsonRpcId | null; error: JsonRpcError };

export const ErrorCodes = {
  ParseError: -32700,
  InvalidRequest: -32600,
  MethodNotFound: -32601,
  InvalidParams: -32602,
  InternalError: -32603,
  /** A handler threw. */
  HandlerError: -32000,
} as const;
