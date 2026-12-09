import type { BuiltinStep, Step } from "./types.js";

const BUILTIN = new Set(["read", "shell", "edit", "write", "finish"]);

/** True for `read`/`shell`/`edit`/`write`/`finish` steps (narrows the type). */
export function isBuiltinStep(step: Step): step is BuiltinStep {
  return BUILTIN.has(step.do);
}

/**
 * Paths a step names directly: `path` of read/edit/write, and the `path` /
 * `paths` / `file` / `files` args of custom steps. Shell commands are not
 * parsed; inspect `step.cmd` yourself.
 */
export function stepPaths(step: Step): string[] {
  const out: string[] = [];
  const add = (v: unknown) => {
    if (typeof v === "string") out.push(v);
    else if (Array.isArray(v)) for (const x of v) if (typeof x === "string") out.push(x);
  };
  if (isBuiltinStep(step)) {
    if (step.do === "read" || step.do === "edit" || step.do === "write") add(step.path);
    return out;
  }
  for (const key of ["path", "paths", "file", "files"]) add(step[key]);
  return out;
}
