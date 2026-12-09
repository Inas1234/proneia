// A small plugin used by the subprocess tests (run under Node and Bun).
import { block, definePlugin } from "../../src/index.js";

definePlugin({
  name: "echo",
  version: "1.0.0",
  systemPrompt: "Use `echo` to repeat text.",
  tools: {
    echo: {
      description: "Repeat `text`",
      sideEffect: "read_only",
      observe: true,
      args: { type: "object", properties: { text: { type: "string" } }, required: ["text"] },
      run: ({ text }) => {
        console.log("this goes to stderr, not the protocol stream");
        return { output: String(text), exitCode: 0 };
      },
    },
  },
  beforeChain: (chain) => (chain.steps.length > 3 ? block("too long") : undefined),
});
