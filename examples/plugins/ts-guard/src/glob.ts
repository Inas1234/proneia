import path from "node:path";

/**
 * Minimal gitignore-flavoured globs, no dependencies:
 * `*` and `?` stay within one path segment, `**` crosses segments, a
 * pattern without `/` matches a name at any depth (`.env` matches
 * `config/.env`), and `dir/**` also matches `dir` itself.
 */
export function globToRegExp(pattern: string): RegExp {
  let p = pattern.replace(/\\/g, "/").trim();
  if (p.endsWith("/")) p += "**";
  const anchored = p.includes("/") && !p.startsWith("**/");
  p = p.replace(/^\.\//, "").replace(/^\//, "");
  let re = "";
  for (let i = 0; i < p.length; i++) {
    const c = p[i]!;
    if (c === "*") {
      if (p[i + 1] === "*") {
        const slashAfter = p[i + 2] === "/";
        i += slashAfter ? 2 : 1;
        re += slashAfter ? "(?:.*/)?" : ".*";
      } else {
        re += "[^/]*";
      }
    } else if (c === "?") {
      re += "[^/]";
    } else {
      re += c.replace(/[.+^${}()|[\]\\]/g, "\\$&");
    }
  }
  // `dir/**` matches `dir` too.
  re = re.replace(/\/\.\*$/, "(?:/.*)?");
  return new RegExp(`^${anchored ? "" : "(?:.*/)?"}${re}$`, process.platform === "win32" ? "i" : "");
}

/** Workspace-relative, forward-slash form of `p`; absolute if outside the workspace. */
export function normalizePath(p: string, workspace: string): string {
  let s = p.trim().replace(/^["']|["']$/g, "");
  const abs = path.isAbsolute(s) ? s : path.resolve(workspace, s);
  const rel = path.relative(workspace, abs);
  s = rel && !rel.startsWith("..") && !path.isAbsolute(rel) ? rel : abs;
  return s.replace(/\\/g, "/");
}

export class PathGuard {
  private readonly compiled: { pattern: string; re: RegExp }[];

  constructor(
    readonly patterns: string[],
    private readonly workspace: string,
  ) {
    this.compiled = patterns.map((pattern) => ({ pattern, re: globToRegExp(pattern) }));
  }

  /** The first pattern `p` matches, if any. */
  match(p: string): string | undefined {
    if (!p) return undefined;
    const norm = normalizePath(p, this.workspace);
    return this.compiled.find(({ re }) => re.test(norm))?.pattern;
  }
}

/**
 * Words of a shell command that could be paths: split on whitespace and
 * shell operators, unquoted, with `--flag=value` reduced to `value`.
 */
export function shellWords(cmd: string): string[] {
  const words = cmd.match(/"[^"]*"|'[^']*'|[^\s"'|;&<>()]+/g) ?? [];
  return words
    .map((w) => w.replace(/^["']|["']$/g, ""))
    .map((w) => (w.startsWith("-") && w.includes("=") ? w.slice(w.indexOf("=") + 1) : w))
    .filter((w) => w.length > 0 && !w.startsWith("-") && !w.startsWith("$"));
}
