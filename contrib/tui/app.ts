// Draws a json-render spec as a TUI in an iskra pane, and exposes its live state and control
// methods (`snapshot`, `act`, `patch`, `exit`) through iskra's structured pane capabilities
// (`iskra pane serve`, ADR-0030). `bin/iskra-tui` runs it; see skills/tui/SKILL.md for the agent's
// side.
//
//   node app.ts prompt                          how to write a spec
//   node app.ts check SPEC                      prints the problems in a spec
//   node app.ts preview SPEC [--size COLSxROWS] [--feed F]
//                                               draws a spec off-screen, after the patches in F,
//                                               and prints the screen
//   node app.ts show SPEC OUT [--feed F] [--iskra BIN] [--opened-by PANE]
//                                               draws a spec, serves pane RPCs on $ISKRA_PANE,
//                                               optionally tails F for JSONL patches, and writes
//                                               the outcome to OUT
//
// The shape follows rex-stack's tui part (github.com/tornikegomareli/rex-stack, MIT).
import { spawn, type ChildProcess } from "node:child_process";
import {
  closeSync,
  fstatSync,
  openSync,
  readFileSync,
  readSync,
  renameSync,
  writeFileSync,
} from "node:fs";
import {
  defineCatalog,
  formatSpecIssues,
  validateSpec,
  type JsonPatch,
  type Spec,
} from "@json-render/core";
import { createSession, createTestTui, runTui, type RunningTui, type TuiSession } from "@json-render/tui";
import { schema, standardComponentDefinitions } from "@json-render/tui/server";
import { createAgent, type AgentApp, type AgentStep } from "tui/agent";

const catalog = defineCatalog(schema, { components: standardComponentDefinitions, actions: {} });

const MAX_STATE_JSON_BYTES = 48 * 1024;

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
  if (!issues.valid) {
    return [formatSpecIssues(issues.issues)];
  }
  // The state, the outcome and the screen would show it all the same.
  return Object.entries(spec.elements)
    .filter(([, element]) => element.props?.agent !== undefined)
    .map(([id]) => `elements.${id}: nothing in a TUI can be hidden from agents, so \`agent\` is not supported. Ask for a password with \`iskra input --password\`.`);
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

function parseSteps(params: unknown): AgentStep[] | null {
  if (!params || typeof params !== "object") {
    return null;
  }
  const obj = params as Record<string, unknown>;
  const rawSteps = Array.isArray(obj.steps) ? obj.steps : typeof obj.action === "string" ? [obj] : null;
  if (!rawSteps) {
    return null;
  }
  const out: AgentStep[] = [];
  for (const item of rawSteps) {
    if (!item || typeof item !== "object") {
      return null;
    }
    const step = item as Record<string, unknown>;
    if (typeof step.action !== "string" || step.action.length === 0) {
      return null;
    }
    const args = Array.isArray(step.args)
      ? step.args.map((a) => (typeof a === "string" ? a : JSON.stringify(a)))
      : [];
    out.push({
      ref: typeof step.ref === "string" ? step.ref : "",
      action: step.action,
      args,
    });
  }
  return out;
}

function parsePatches(params: unknown): JsonPatch[] | null {
  if (Array.isArray(params)) {
    return params.every((p) => p && typeof p === "object" && typeof (p as Record<string, unknown>).op === "string" && typeof (p as Record<string, unknown>).path === "string")
      ? (params as JsonPatch[])
      : null;
  }
  if (!params || typeof params !== "object") {
    return null;
  }
  const obj = params as Record<string, unknown>;
  if (Array.isArray(obj.patches)) {
    return parsePatches(obj.patches);
  }
  if (typeof obj.op === "string" && typeof obj.path === "string") {
    return [obj as unknown as JsonPatch];
  }
  return null;
}

function startPaneBridge(
  app: RunningTui,
  getDriver: () => ReturnType<typeof createAgent> | null,
  iskraBin: string,
  openedBy: number | null,
): () => void {
  if (!process.env.ISKRA_PANE) {
    return () => {};
  }

  let child: ChildProcess;
  try {
    child = spawn(
      iskraBin,
      [
        "pane",
        "serve",
        "--method",
        "snapshot:Return the TUI's current components, screen lines, and session state",
        "--method",
        "act:Run one or more component steps (focus, press, type, or a component action)",
        "--schema",
        'act={"type":"object","properties":{"steps":{"type":"array","items":{"type":"object","properties":{"ref":{"type":"string"},"action":{"type":"string"},"args":{"type":"array","items":{"type":"string"}}},"required":["action"]}}},"required":["steps"]}',
        "--method",
        "patch:Apply one JSON patch or an array of JSON patches to the live TUI",
        "--schema",
        'patch={"type":"object","properties":{"patches":{"type":"array"},"op":{"type":"string"},"path":{"type":"string"},"value":{}}}',
        "--method",
        "exit:Close the TUI with an optional result and exitCode",
        "--schema",
        'exit={"type":"object","properties":{"result":{},"exitCode":{"type":"integer"}}}',
      ],
      { stdio: ["pipe", "pipe", "ignore"] },
    );
  } catch {
    return () => {};
  }

  let closed = false;
  let lastStateJson = "";
  let stateTimer: ReturnType<typeof setTimeout> | null = null;

  const sendLine = (msg: Record<string, unknown>): void => {
    if (closed || !child.stdin || child.stdin.destroyed) {
      return;
    }
    try {
      child.stdin.write(`${JSON.stringify(msg)}\n`);
    } catch {
      // Ignore write failures during shutdown.
    }
  };

  const pushState = (force = false): void => {
    if (closed) return;
    const stateObj: Record<string, unknown> = {
      tui: true,
      status: app.session.status.phase,
    };
    if (openedBy !== null) {
      stateObj.opened_by = openedBy;
    }
    try {
      const encodedModel = JSON.stringify(app.session.state);
      if (Buffer.byteLength(encodedModel, "utf8") <= MAX_STATE_JSON_BYTES) {
        stateObj.state = app.session.state;
      } else {
        stateObj.state_truncated = true;
      }
    } catch {
      // Ignore unserializable state.
    }
    const serialized = JSON.stringify(stateObj);
    if (!force && serialized === lastStateJson) {
      return;
    }
    lastStateJson = serialized;
    sendLine({ type: "set_state", state: stateObj });
  };

  const scheduleState = (): void => {
    if (closed) return;
    if (stateTimer) return;
    stateTimer = setTimeout(() => {
      stateTimer = null;
      pushState(false);
    }, 50);
  };

  const unsubscribe = app.session.subscribe(scheduleState);
  pushState(true);

  const handleCall = (id: number, method: string, params: unknown): void => {
    try {
      if (method === "snapshot") {
        const driver = getDriver();
        if (!driver) {
          sendLine({ id, code: "not_ready", error: "TUI driver is not ready yet" });
          return;
        }
        const snap = driver.snapshot();
        sendLine({
          id,
          result: {
            ...snap,
            status: app.session.status,
            state: app.session.state,
          },
        });
      } else if (method === "act") {
        const driver = getDriver();
        if (!driver) {
          sendLine({ id, code: "not_ready", error: "TUI driver is not ready yet" });
          return;
        }
        const steps = parseSteps(params);
        if (!steps) {
          sendLine({
            id,
            code: "invalid_params",
            error: "expected { steps: [{ ref, action, args }] } or { ref, action, args }",
          });
          return;
        }
        const res = driver.act({ steps });
        pushState(false);
        sendLine({ id, result: res });
      } else if (method === "patch") {
        const patches = parsePatches(params);
        if (!patches || patches.length === 0) {
          sendLine({
            id,
            code: "invalid_params",
            error: "expected a JSON patch ({ op, path, value }) or { patches: [...] }",
          });
          return;
        }
        // The session drops a patch it cannot apply without a word, and does not count it.
        const count = () => {
          const { status } = app.session;
          return "patchCount" in status ? status.patchCount : 0;
        };
        const ignored = patches.filter((patch) => {
          const before = count();
          app.session.dispatch({ type: "stream.patch", patch });
          return count() === before;
        });
        pushState(false);
        sendLine({
          id,
          result: {
            applied: patches.length - ignored.length,
            ignored: ignored.map((patch) => patch.path),
            status: app.session.status,
            state: app.session.state,
          },
        });
      } else if (method === "exit") {
        const obj = params && typeof params === "object" ? (params as Record<string, unknown>) : {};
        const exitCode = typeof obj.exitCode === "number" ? obj.exitCode : 0;
        const result = obj.result;
        sendLine({ id, result: { closing: true, exitCode } });
        setImmediate(() => app.stop(result, exitCode));
      } else {
        sendLine({ id, code: "unknown_method", error: `unsupported method: ${method}` });
      }
    } catch (err) {
      sendLine({
        id,
        code: "handler_error",
        error: err instanceof Error ? err.message : String(err),
      });
    }
  };

  if (child.stdout) {
    const decoder = new TextDecoder();
    let buffer = "";
    child.stdout.on("data", (chunk: Buffer) => {
      buffer += decoder.decode(chunk, { stream: true });
      let nl = buffer.indexOf("\n");
      while (nl >= 0) {
        const line = buffer.slice(0, nl).trim();
        buffer = buffer.slice(nl + 1);
        if (line) {
          try {
            const msg = JSON.parse(line) as Record<string, unknown>;
            if (msg.type === "call" && typeof msg.id === "number" && typeof msg.method === "string") {
              handleCall(msg.id, msg.method, msg.params);
            }
          } catch {
            // Ignore malformed control lines.
          }
        }
        nl = buffer.indexOf("\n");
      }
    });
  }

  child.on("error", () => {
    closed = true;
  });
  child.on("exit", () => {
    closed = true;
  });
  // A write to a bridge that is gone fails here, not where it is made.
  child.stdin?.on("error", () => {
    closed = true;
  });

  return () => {
    if (closed) {
      unsubscribe();
      return;
    }
    closed = true;
    unsubscribe();
    if (stateTimer) {
      clearTimeout(stateTimer);
      stateTimer = null;
    }
    try {
      // The bridge passes on what it was sent and ends by itself.
      child.stdin?.end();
    } catch {
      // Ignore cleanup errors.
    }
  };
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
    .join("\n")
    // It keeps a value out of json-render's own snapshot only; see `problems`.
    .replaceAll(', agent?: "secret" | "hidden"', "");
  return `${generic}

LAYOUT IN THE TERMINAL:
- \`size\` is how much of its parent Stack an element takes along the Stack's direction: a positive integer is that many cells (rows in a vertical Stack, columns in a horizontal one), a negative integer is a share of the room left over (-2 gets twice what -1 gets).
- Without \`size\`, in a vertical Stack: Text takes its lines, Button 1 row, Meter 1 (2 with a label), Sparkline 3 (4 with a label), Chart and Canvas 8, a Table or Listbox of up to 8 rows takes its rows, and a longer one and a ScrollArea share what is left. In a horizontal Stack: a Button and a one-line Text take their width, everything else shares what is left.
- Give a horizontal Stack that is one row of a screen its own \`size\` (1 for a line of Text). Otherwise a child's \`size\`, meant as its width, also counts as the row's height.
- A Meter's \`value\` goes from 0 to 1.
- \`label\` is drawn above a Meter, Sparkline, Table, Listbox, CheckboxGroup, Input and Textarea. A ScrollArea's label is not drawn: put it in a Stack with a \`border\` and a \`title\`.

IN ISKRA:
- Show only real data: values you read, measured, computed or were given. Never invent sample numbers, rows, names or results to fill a component. When there is no data yet, seed an empty array or a Text that says so, and fill it later with \`iskra pane call <pane> patch\` or a \`--feed\` file.
- The spec is a file, not a stream: write the patches (or one JSON object with root, elements and state) to it. The helper's \`open\` refuses a spec with problems and prints them; \`check FILE\` does only that, and \`preview FILE [--feed FEED]\` prints the screen as text, after the patches in FEED.
- Live data: while the TUI runs, it registers \`patch\`, \`snapshot\`, \`act\` and \`exit\` RPC methods on its pane (\`iskra pane caps --all --json\` finds it). Send live JSON patches with \`iskra pane call <pane> patch '{"op":"replace","path":"/state/progress","value":0.8}'\`, or pass \`--feed FEED\` to tail JSONL patch lines appended by a background script. Values the person changed in the TUI are not overwritten.
- Give each button that ends the TUI an exit action whose result says what the person chose.
- Nothing typed in a TUI is hidden: it is in the pane's state, the answers to \`snapshot\` and \`patch\`, the outcome and the screen. Ask for a password or a token with \`iskra input --password\` instead.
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
  // With a feed, the screen is the one the TUI would show after the patches the file holds.
  const from = option(args.slice(1), "--feed");
  if (from) {
    let patches: string;
    try {
      patches = readFileSync(from, "utf8");
    } catch (err) {
      process.stderr.write(`can't read the feed ${from}: ${err instanceof Error ? err.message : String(err)}\n`);
      process.exit(1);
    }
    tui.session.dispatch({ type: "stream.chunk", chunk: patches.endsWith("\n") ? patches : `${patches}\n` });
  }
  tui.settle();
  process.stdout.write(`${tui.screen().map((line) => line.trimEnd()).join("\n")}\n`);
  process.exit(0);
} else if (command === "show" && args.length >= 2) {
  const [path, out, ...rest] = args;
  let driver: ReturnType<typeof createAgent> | null = null;
  const app = runTui({
    spec: await checked(path),
    mouse: true,
    agent: {
      // `runApp` asks first whether this process is the library's own MCP server (`app mcp`).
      // It never is: the pane bridge below serves the TUI instead.
      serve: () => false,
      listen(agentApp: AgentApp) {
        driver = createAgent(agentApp, { allow: () => true });
      },
    },
  });
  const iskraBin = option(rest, "--iskra") ?? process.env.ISKRA_BIN ?? "iskra";
  const openedByRaw = option(rest, "--opened-by");
  const openedBy = openedByRaw && /^\d+$/.test(openedByRaw) ? Number(openedByRaw) : null;
  const stopBridge = startPaneBridge(app, () => driver, iskraBin, openedBy);
  const from = option(rest, "--feed");
  const stopFeed = from ? feed(app.session, from) : null;
  const outcome = await app.done();
  stopFeed?.();
  stopBridge();
  const tmp = `${out}.tmp`;
  writeFileSync(tmp, JSON.stringify(outcome), { mode: 0o600 });
  renameSync(tmp, out);
  process.exit(0);
} else {
  process.stderr.write(
    "usage: app.ts prompt | check SPEC | preview SPEC [--size COLSxROWS] [--feed FILE] | show SPEC OUT [--feed FILE] [--iskra BIN] [--opened-by PANE]\n",
  );
  process.exit(2);
}
