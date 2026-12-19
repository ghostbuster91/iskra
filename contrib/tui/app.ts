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
import { closeSync, fstatSync, openSync, readFileSync, readSync, writeFileSync } from "node:fs";
import { defineCatalog, formatSpecIssues, validateSpec, type Spec } from "@json-render/core";
import { createSession, createTestTui, runTui, type TuiSession } from "@json-render/tui";
import { schema, standardComponentDefinitions } from "@json-render/tui/server";
import { agentServer } from "tui/agent";

const catalog = defineCatalog(schema, { components: standardComponentDefinitions, actions: {} });

// A spec file is one JSON object with `root`, or JSON patches one a line, as the prompt shows.
async function load(path: string): Promise<Spec | null> {
  const text = readFileSync(path, "utf8");
  try {
    const spec = JSON.parse(text);
    if (spec && typeof spec === "object" && "root" in spec) {
      return spec;
    }
  } catch {
    // Not one object, so patches.
  }
  const session = createSession();
  await session.consumeStream(
    (async function* () {
      yield text.endsWith("\n") ? text : `${text}\n`;
    })(),
  );
  return session.spec;
}

function problems(spec: Spec | null): string[] {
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
  const spec = await load(path);
  const found = problems(spec);
  if (found.length > 0 || !spec) {
    process.stderr.write(`${found.join("\n")}\n`);
    process.exit(1);
  }
  return spec;
}

// Calls `onChunk` with what is appended to `path` from now on, and with what it already holds.
// It polls, so a feed written by any program (a shell `>>`, a benchmark, an agent) is picked up
// without the writer knowing about us. A file that shrinks was rewritten: it is read again from
// the start.
function follow(path: string, onChunk: (text: string) => void): void {
  let offset = 0;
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
      const size = fstatSync(fd).size;
      if (size < offset) {
        offset = 0;
        decoder = new TextDecoder();
      }
      while (offset < size) {
        const n = readSync(fd, buffer, 0, Math.min(buffer.length, size - offset), offset);
        if (n <= 0) break;
        offset += n;
        onChunk(decoder.decode(buffer.subarray(0, n), { stream: true }));
      }
    } finally {
      closeSync(fd);
    }
  };
  read();
  setInterval(read, 100);
}

function feed(session: TuiSession, path: string): void {
  // A chunk applies each whole line as a patch, to the elements or the state, and keeps a partial
  // line for the next chunk. State the person changed in the TUI is not overwritten.
  follow(path, (chunk) => session.dispatch({ type: "stream.chunk", chunk }));
}

function size(args: string[]): { columns: number; rows: number } {
  const at = args.indexOf("--size");
  const match = at >= 0 ? /^(\d+)x(\d+)$/.exec(args[at + 1] ?? "") : null;
  if (at >= 0 && !match) {
    process.stderr.write("--size takes COLSxROWS, like 100x30\n");
    process.exit(2);
  }
  return match ? { columns: Number(match[1]), rows: Number(match[2]) } : { columns: 100, rows: 30 };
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
- The spec is a file, not a stream: write the patches (or one JSON object with root, elements and state) to it, then run \`iskra-tui check FILE\` and \`iskra-tui preview FILE\`.
- Live data: \`iskra-tui open FILE --feed FEED\` applies each JSON patch line appended to FEED while the TUI runs, e.g. {"op":"replace","path":"/state/progress","value":0.8} or {"op":"add","path":"/state/rows/-","value":{...}}. Values the person changed in the TUI are not overwritten.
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
  if (from) {
    feed(app.session, from);
  }
  const outcome = await app.done();
  writeFileSync(out, JSON.stringify(outcome));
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
