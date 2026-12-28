#!/usr/bin/env node
// A feed for progress.json: runs `cargo test` and appends what libtest prints, as JSON patches, to
// a feed file the TUI tails. libtest has no stable machine-readable output, so this reads its text.
//
//   iskra-tui open progress.json --feed FEED          (in the background)
//   cargo-test.ts FEED [cargo test arguments...]      (where cargo is on PATH)
//
// With no arguments it tests the whole workspace. cargo's own output goes to FEED.log, and a line
// with the totals is printed at the end. It exits with cargo's exit code. In an iskra pane it also
// reports the progress to the sidebar, as the `tests` record of $ISKRA_PANE.
import { type ChildProcess, spawn } from "node:child_process";
import { appendFileSync, createWriteStream, writeFileSync } from "node:fs";
import { createInterface } from "node:readline";

type Target = {
  label: string;
  total: number;
  passed: number;
  failed: number;
  ignored: number;
  time: string;
  state: "queued" | "running" | "ok" | "FAILED";
  startedAt: number;
};

const [feed, ...given] = process.argv.slice(2);
if (!feed || feed.startsWith("-")) {
  process.stderr.write("usage: cargo-test.ts FEED [cargo test arguments...]\n");
  process.exit(2);
}
// `cargo test -p x -- filter`: what follows `--` goes to the test binaries.
const dashes = given.indexOf("--");
const cargoArgs = dashes < 0 ? given : given.slice(0, dashes);
const testArgs = dashes < 0 ? [] : given.slice(dashes + 1);
const selection = cargoArgs.length > 0 ? cargoArgs : ["--workspace"];

const rawLogPath = `${feed}.log`;
const rawLog = createWriteStream(rawLogPath);
const startedAt = Date.now();

const targets = new Map<string, Target>();
const failedTests: string[] = [];
const failureOutput: string[] = [];
const recent: string[] = [];
const perSecond: number[] = new Array(60).fill(0);
let finishedThisSecond = 0;
let phase = "Starting";
let detail = "";
let bad = false;

function target(key: string, label: string): Target {
  let found = targets.get(key);
  if (!found) {
    found = { label, total: 0, passed: 0, failed: 0, ignored: 0, time: "", state: "queued", startedAt: 0 };
    targets.set(key, found);
  }
  return found;
}

const done = (t: Target): number => t.passed + t.failed + t.ignored;

function clock(ms: number): string {
  const seconds = Math.floor(ms / 1000);
  return `${Math.floor(seconds / 60)}:${String(seconds % 60).padStart(2, "0")}`;
}

function totals(): { total: number; done: number; passed: number; failed: number; ignored: number } {
  const sum = { total: 0, done: 0, passed: 0, failed: 0, ignored: 0 };
  for (const t of targets.values()) {
    sum.total += Math.max(t.total, done(t));
    sum.done += done(t);
    sum.passed += t.passed;
    sum.failed += t.failed;
    sum.ignored += t.ignored;
  }
  return sum;
}

// The state progress.json draws.
function view(): Record<string, unknown> {
  const sum = totals();
  const rows = [...targets.entries()]
    .filter(([, t]) => t.total > 0 || done(t) > 0 || t.state === "running")
    .map(([key, t]) => ({
      value: key,
      cells: [
        t.label,
        `${done(t)}/${Math.max(t.total, done(t))}`,
        String(t.passed),
        String(t.failed),
        String(t.ignored),
        t.state === "running" ? clock(Date.now() - t.startedAt) : t.time,
        t.state,
      ],
    }));
  return {
    title: `cargo test ${[...selection, ...(testArgs.length > 0 ? ["--", ...testArgs] : [])].join(" ")}`,
    phase,
    detail,
    bad,
    elapsed: clock(Date.now() - startedAt),
    progress: sum.total > 0 ? sum.done / sum.total : 0,
    summary:
      sum.total > 0
        ? `${sum.done}/${sum.total} tests · ${sum.passed} passed · ${sum.failed} failed · ${sum.ignored} ignored`
        : "No tests have run yet.",
    trend_label: "Tests finished per second (last 60 s)",
    trend: [...perSecond],
    columns: [
      { label: "Target", width: 28 },
      { label: "Done", width: 11, align: "right" },
      { label: "Passed", width: 7, align: "right" },
      { label: "Failed", width: 7, align: "right" },
      { label: "Ignored", width: 8, align: "right" },
      { label: "Time", width: 9, align: "right" },
      { label: "State", width: 9 },
    ],
    rows,
    // The template shows none when the first line is empty.
    problems: [
      ...failedTests.map((name) => `✗ ${name}`),
      ...(failedTests.length > 0 && failureOutput.length > 0 ? [""] : []),
      ...failureOutput,
    ],
    log: recent.slice(-40),
  };
}

// Only the keys that changed are sent, a few times a second, however fast the tests finish.
writeFileSync(feed, "");
const sent = new Map<string, string>();
function flush(): void {
  let out = "";
  for (const [key, value] of Object.entries(view())) {
    const json = JSON.stringify(value);
    if (sent.get(key) !== json) {
      sent.set(key, json);
      out += `{"op":"replace","path":"/state/${key}","value":${json}}\n`;
    }
  }
  if (out) {
    appendFileSync(feed, out);
  }
}

// One after another, or the last `working` could arrive after `clear` and stay for good.
let sidebarCalls = Promise.resolve();
function sidebar(args: string[]): void {
  if (!process.env.ISKRA_PANE) {
    return;
  }
  sidebarCalls = sidebarCalls.then(
    () =>
      new Promise((done) => {
        // The sidebar is extra: the run goes on without it.
        spawn(process.env.ISKRA_BIN ?? "iskra", ["set-status", ...args, "--id", "tests"], { stdio: "ignore" })
          .on("error", () => done())
          .on("exit", () => done());
      }),
  );
}

const timers = [
  setInterval(flush, 200),
  setInterval(() => {
    perSecond.push(finishedThisSecond);
    perSecond.shift();
    finishedThisSecond = 0;
  }, 1000),
  setInterval(() => {
    const sum = totals();
    if (sum.total > 0) {
      const failed = sum.failed > 0 ? `, ${sum.failed} failed` : "";
      sidebar([
        "working",
        "--progress",
        String(Math.floor((100 * sum.done) / sum.total)),
        "--message",
        `tests ${sum.done}/${sum.total}${failed}`,
      ]);
    } else {
      sidebar(["working", "--message", phase.toLowerCase()]);
    }
  }, 2000),
];

let running: ChildProcess | null = null;
let stopped = false;
for (const [signal, number] of [
  ["SIGHUP", 1],
  ["SIGINT", 2],
  ["SIGTERM", 15],
] as const) {
  process.on(signal, async () => {
    if (stopped) {
      return;
    }
    stopped = true;
    timers.forEach(clearInterval);
    if (running?.pid) {
      try {
        // cargo and the test binary it runs.
        process.kill(-running.pid, "SIGTERM");
      } catch {
        // It has just ended.
      }
    }
    phase = "Stopped";
    bad = true;
    flush();
    sidebar(["clear"]);
    await sidebarCalls;
    process.exit(128 + number);
  });
}

// Runs cargo and calls `onLine` with each line it and the test binaries print. stdout and stderr
// share one pipe, so cargo's "Running ..." lines (stderr) stay in order with the tests' results
// (stdout).
function cargo(args: string[], onLine: (line: string) => void): Promise<number> {
  rawLog.write(`\n$ cargo ${args.join(" ")}\n`);
  return new Promise((resolve) => {
    const quoted = args.map((arg) => `'${arg.replaceAll("'", `'\\''`)}'`).join(" ");
    const child = spawn("sh", ["-c", `exec cargo ${quoted} 2>&1`], {
      stdio: ["ignore", "pipe", "inherit"],
      env: { ...process.env, CARGO_TERM_COLOR: "never" },
      // A process group of its own, to stop all of it.
      detached: true,
    });
    running = child;
    const lines = createInterface({ input: child.stdout });
    lines.on("line", (line) => {
      rawLog.write(`${line}\n`);
      onLine(line);
    });
    // Resolved when cargo has exited and its last line was read, whichever comes second.
    let code: number | null = null;
    let closed = false;
    child.on("exit", (exitCode) => {
      code = exitCode ?? 1;
      if (closed) {
        resolve(code);
      }
    });
    child.on("error", (err) => {
      rawLog.write(`can't start cargo: ${err}\n`);
      resolve(127);
    });
    lines.on("close", () => {
      closed = true;
      if (code !== null) {
        resolve(code);
      }
    });
  });
}

const RUNNING = /^\s*Running (?:unittests )?(\S+) \((\S+)\)$/;
const DOCTESTS = /^\s*Doc-tests (\S+)$/;
const RESULT =
  /^test result: (ok|FAILED)\. (\d+) passed; (\d+) failed; (\d+) ignored; \d+ measured; \d+ filtered out; finished in ([\d.]+)s$/;

// The test target a "Running" or "Doc-tests" line of cargo announces.
function announced(line: string): Target | null {
  const run = RUNNING.exec(line);
  if (run) {
    const [, source, executable] = run;
    const name = executable.replace(/^.*\//, "").replace(/-[0-9a-f]{16}$/, "");
    const kind = source.endsWith("lib.rs") ? "" : ` (${source.replace(/^src\//, "")})`;
    return target(executable, `${name}${kind}`);
  }
  const doc = DOCTESTS.exec(line);
  return doc ? target(`doc:${doc[1]}`, `${doc[1]} (doc)`) : null;
}

// Keeps the last lines of a step, for when it fails.
function keep(tail: string[], line: string): void {
  tail.push(line);
  if (tail.length > 60) {
    tail.shift();
  }
}

async function build(): Promise<number> {
  phase = "Building";
  detail = "cargo test --no-run";
  let crates = 0;
  const tail: string[] = [];
  const code = await cargo(["test", ...selection, "--no-run"], (line) => {
    keep(tail, line);
    const compiling = /^\s*Compiling (\S+)/.exec(line);
    if (compiling) {
      crates += 1;
      detail = `compiled ${crates} crates, now ${compiling[1]}`;
    }
  });
  if (code !== 0) {
    failureOutput.push(...tail);
  }
  return code;
}

// Counts the tests of each target before they run, so the meter has a total from the start.
async function list(): Promise<void> {
  phase = "Listing tests";
  detail = "cargo test -- --list";
  let current: Target | null = null;
  await cargo(["test", ...selection, "--", "--list", "--format", "terse", ...testArgs], (line) => {
    const next = announced(line);
    if (next) {
      current = next;
    } else if (current && line.endsWith(": test")) {
      current.total += 1;
    }
  });
}

async function run(): Promise<number> {
  phase = "Running tests";
  detail = "";
  let current: Target | null = null;
  let inFailures = false;
  const tail: string[] = [];
  // cargo refuses the flag when it is given twice.
  const flag = selection.includes("--no-fail-fast") ? [] : ["--no-fail-fast"];
  const code = await cargo(["test", ...selection, ...flag, "--", ...testArgs], (line) => {
    const next = announced(line);
    if (next) {
      current = next;
      current.state = "running";
      current.startedAt = Date.now();
      current.passed = 0;
      current.failed = 0;
      current.ignored = 0;
      inFailures = false;
      detail = current.label;
      return;
    }
    if (!current) {
      keep(tail, line);
      return;
    }
    const count = /^running (\d+) tests?$/.exec(line);
    if (count) {
      current.total = Number(count[1]);
      return;
    }
    const result = RESULT.exec(line);
    if (result) {
      // libtest's own count: it corrects a result line lost to output a child process wrote
      // into the middle of it.
      current.passed = Number(result[2]);
      current.failed = Number(result[3]);
      current.ignored = Number(result[4]);
      current.total = done(current);
      current.time = `${result[5]}s`;
      current.state = result[1] === "ok" ? "ok" : "FAILED";
      bad = bad || current.state === "FAILED";
      inFailures = false;
      return;
    }
    if (inFailures) {
      if (failureOutput.length < 400) {
        failureOutput.push(line);
      } else if (failureOutput.length === 400) {
        failureOutput.push(`… the rest is in ${rawLogPath}`);
      }
      return;
    }
    if (line === "failures:") {
      inFailures = true;
      failureOutput.push(`── ${current.label} ──`);
      return;
    }
    const test = /^test (.+?) \.\.\. (ok|FAILED|ignored)\b/.exec(line);
    if (test) {
      const [, name, outcome] = test;
      if (outcome === "ok") {
        current.passed += 1;
      } else if (outcome === "ignored") {
        current.ignored += 1;
      } else {
        current.failed += 1;
        failedTests.push(`${current.label} :: ${name}`);
        bad = true;
      }
      finishedThisSecond += 1;
      recent.push(`${outcome.padEnd(7)} ${name}`);
      if (recent.length > 200) {
        recent.splice(0, recent.length - 200);
      }
      return;
    }
    const slow = /^test (.+) has been running for over (\d+) seconds$/.exec(line);
    if (slow) {
      recent.push(`slow    ${slow[1]} (over ${slow[2]} s)`);
    }
  });
  if (code !== 0 && !current) {
    failureOutput.push(...tail);
  }
  return code;
}

// A run that was stopped is ended by the handler of the signal.
async function unlessStopped<T>(step: Promise<T>): Promise<T> {
  const got = await step;
  return stopped ? new Promise(() => {}) : got;
}

let code = await unlessStopped(build());
if (code !== 0) {
  phase = "Build failed";
  detail = `cargo exited with ${code}`;
  bad = true;
} else {
  await unlessStopped(list());
  code = await unlessStopped(run());
  for (const t of targets.values()) {
    if (t.state === "running") {
      // cargo ended without this target's result line: its binary crashed or was killed.
      t.state = "FAILED";
      bad = true;
    }
  }
  bad = bad || code !== 0;
  const sum = totals();
  phase = bad ? "Failed" : "Passed";
  detail = bad
    ? `${sum.failed} failed of ${sum.done}, cargo exited with ${code}`
    : `all ${sum.passed} passed, ${sum.ignored} ignored`;
}

timers.forEach(clearInterval);
flush();
sidebar(["clear"]);
await sidebarCalls;
process.stdout.write(
  `${JSON.stringify({ phase, detail, exitCode: code, ...totals(), elapsed: clock(Date.now() - startedAt), failedTests, log: rawLogPath })}\n`,
);
rawLog.end(() => process.exit(code));
