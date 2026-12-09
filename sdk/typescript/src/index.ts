/**
 * @prometheus-agent/sdk: write Prometheus plugins in TypeScript.
 *
 * A plugin is a process that speaks newline-delimited JSON-RPC 2.0 on
 * stdin/stdout. `definePlugin` implements the protocol; you supply handlers.
 */
export {
  definePlugin,
  runPlugin,
  PluginServer,
  RpcError,
  block,
  proceed,
  replace,
  normalizeSideEffect,
  type PluginDefinition,
  type PluginContext,
  type PluginRuntime,
  type RunOptions,
  type ToolDefinition,
  type ToolResult,
  type PredicateDefinition,
  type PredicateCheck,
  type CommandDefinition,
  type CommandHandler,
  type SideEffectInput,
} from "./plugin.js";
export * from "./types.js";
export { stepPaths, isBuiltinStep } from "./steps.js";
