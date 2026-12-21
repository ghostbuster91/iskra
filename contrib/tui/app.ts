// Draws a json-render spec as a TUI in an iskra pane, and lets the agent that opened it read and
// use it over MCP. `bin/iskra-tui` runs it; see skills/tui/SKILL.md for the agent's side.
//
//   node app.ts prompt                          how to write a spec
//   node app.ts check SPEC                      prints the problems in a spec
//   node app.ts preview SPEC [--size COLSxROWS] draws a spec off-screen and prints the screen
//   node app.ts show NAME SPEC OUT [--feed F]   draws a spec, applies the JSON patches appended to
//                                               F while it runs, and writes the outcome to OUT
//   node app.ts mcp NAME                        the MCP server for the TUI named NAME
//
// The shape follows rex-stack's tui part (github.com/tornikegomareli/rex-stack, MIT).
import {
  closeSync,
  fstatSync,
  openSync,
  readFileSync,
  readSync,
  renameSync,
  writeFileSync,
} from "node:fs";
import { defineCatalog, formatSpecIssues, validateSpec, type Spec } from "@json-render/core";
import { createSession, createTestTui, runTui, type TuiSession } from "@json-render/tui";
import { schema, standardComponentDefinitions } from "@json-render/tui/server";
import { agentServer } from "tui/agent";

const catalog = defineCatalog(schema, { components: standardComponentDefinitions, actions: {} });

// A spec file is one JSON object with `root`, or JSON patches one a line, as the prompt shows.
async function load(path: string): Promise<{ spec: Spec | null; error?: string }> {
  let text: string;
  try {
    text = readFileSync(path, "utf8");
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    return { spec: null, error: `can't read ${path}: ${msg}` };
  }
  let parseError: string | undefined;
  try {
    const spec = JSON.parse(text);
    if (spec && typeof spec === "object" && "root" in spec) {
      return { spec };
    }
  } catch (err) {
    // Not one object — may be JSONL patches, or a broken single JSON object.
    parseError = err instanceof Error ? err.message : String(err);
  }
  const session = createSession();
  await session.consumeStream(
    (async function* () {
      yield text.endsWith("\n") ? text : `${text}\n`;
    })(),
  );
  if (!session.spec?.root && parseError) {
    return { spec: null, error: `invalid JSON (${parseError})` };
  }
  return { spec: session.spec };
}

function problems(spec: Spec | null, loadError?: string): string[] {
  if (loadError) {
    return [loadError];
  }
  if (!spec || !spec.root) {
    return ["the file has no spec: no JSON object with a root, and no patches that set /root"];
  }
  const found = catalog.validate(spec);
  if (!found.success) {
    return found.error?.issues.map((i) => `${i.path.join(".")}: ${i.message}`) ?? ["not a valid spec"];
  }
  const issues = validateSpec(spec);
  return issues.valid ? [] : [formatSpecIssues(issues.issues)];
}

// Loads a spec and exits 1 with its problems on stderr when it has any.
async function checked(path: string): Promise<Spec> {
  const { spec, error } = await load(path);
  const found = problems(spec, error);
  if (found.length > 0 || !spec) {
    process.stderr.write(`${found.join("\n")}\n`);
    process.exit(1);
  }
  return spec;
}

// Calls `onChunk` with what is appended to `path` from now on, and with what it already holds.
// It polls, so a feed written by any program (a shell `>>`, a benchmark, an agent) is picked up
// without the writer knowing about us. A file that shrinks or is replaced (new inode) is read
// again from the start.
function follow(path: string, onChunk: (text: string) => void): () => void {
  let offset = 0;
  let inode: number | null = null;
  let decoder = new TextDecoder();
  const buffer = Buffer.alloc(64 * 1024);
  const read = (): void => {
    let fd: number;
    try {
      fd = openSync(path, "r");
    } catch {
      return; // Not there yet.
    }
    try {
      const st = fstatSync(fd);
      if (!st.isFile()) {
        return;
      }
      const replaced = inode !== null && st.ino !== inode;
      inode = st.ino;
      if (replaced || st.size < offset) {
        if (offset > 0) {
          // Flush any dangling partial line before replaying from byte 0.
          onChunk("\n");
        }
        offset = 0;
        decoder = new TextDecoder();
      }
      while (offset < st.size) {
        const n = readSync(fd, buffer, 0, Math.min(buffer.length, st.size - offset), offset);
        if (n <= 0) break;
        offset += n;
        onChunk(decoder.decode(buffer.subarray(0, n), { stream: true }));
      }
    } catch {
      // Never crash the TUI from a transient feed error while the terminal is in raw mode.
    } finally {
      closeSync(fd);
    }
  };
  read();
  const timer = setInterval(read, 100);
  return () => clearInterval(timer);
}

function feed(session: TuiSession, path: string): () => void {
  // A chunk applies each whole line as a patch, to the elements or the state, and keeps a partial
  // line for the next chunk. State the person changed in the TUI is not overwritten.
  return follow(path, (chunk) => session.dispatch({ type: "stream.chunk", chunk }));
}

function size(args: string[]): { columns: number; rows: number } {
  const at = args.indexOf("--size");
  const match = at >= 0 ? /^(\d+)x(\d+)$/.exec(args[at + 1] ?? "") : null;
  if (at >= 0 && !match) {
    process.stderr.write("--size takes COLSxROWS, like 100x30\n");
    process.exit(2);
  }
  if (!match) {
    return { columns: 100, rows: 30 };
  }
  const columns = Number(match[1]);
  const rows = Number(match[2]);
  if (columns < 1 || columns > 500 || rows < 1 || rows > 500) {
    process.stderr.write("--size must be between 1x1 and 500x500\n");
    process.exit(2);
  }
  return { columns, rows };
}

function option(args: string[], name: string): string | undefined {
  const at = args.indexOf(name);
  return at >= 0 ? args[at + 1] : undefined;
}

// json-render's prompt is written for a UI generator that fills screens with made-up examples. An
// agent here shows real results (tests, benchmarks, a deploy), so that advice is dropped and the
// opposite rule added, with how the TUI gets live data and how it answers.
function prompt(): string {
  const generic = catalog
    .prompt()
    .split("\n")
    .filter((line) => !/realistic sample data|Never leave arrays empty/i.test(line))
    .join("\n");
  return `${generic}

IN ISKRA:
- Show only real data: values you read, measured, computed or were given. Never invent sample numbers, rows, names or results to fill a component. When there is no data yet, seed an empty array or a Text that says so, and fill it later through the feed.
- The spec is a file, not a stream: write the patches (or one JSON object with root, elements and state) to it, then validate with the helper's \`check FILE\` and \`preview FILE\` subcommands.
- Live data: open with \`open FILE --feed FEED\` to apply each JSON patch line appended to FEED while the TUI runs, e.g. {"op":"replace","path":"/state/progress","value":0.8} or {"op":"add","path":"/state/rows/-","value":{...}}. Values the person changed in the TUI are not overwritten.
- Give each button that ends the TUI an exit action whose result says what the person chose.
`;
}

const [command, ...args] = process.argv.slice(2);

if (command === "prompt") {
  process.stdout.write(prompt());
} else if (command === "check" && args.length === 1) {
  await checked(args[0]);
} else if (command === "preview" && args.length >= 1) {
  const spec = await checked(args[0]);
  const tui = createTestTui({ spec, ...size(args.slice(1)) });
  tui.settle();
  process.stdout.write(`${tui.screen().map((line) => line.trimEnd()).join("\n")}\n`);
  process.exit(0);
} else if (command === "show" && args.length >= 3) {
  const [name, path, out] = args;
  const app = runTui({
    spec: await checked(path),
    mouse: true,
    agent: agentServer({ name, allow: () => true }),
  });
  const from = option(args.slice(3), "--feed");
  const stopFeed = from ? feed(app.session, from) : null;
  const outcome = await app.done();
  stopFeed?.();
  const tmp = `${out}.tmp`;
  writeFileSync(tmp, JSON.stringify(outcome), { mode: 0o600 });
  renameSync(tmp, out);
  process.exit(0);
} else if (command === "mcp" && args.length === 1) {
  // tui/agent serves MCP when the first argument is "mcp".
  agentServer({ name: args[0], allow: () => true }).serve();
} else {
  process.stderr.write(
    "usage: app.ts prompt | check SPEC | preview SPEC [--size COLSxROWS] | show NAME SPEC OUT [--feed FILE] | mcp NAME\n",
  );
  process.exit(2);
}
