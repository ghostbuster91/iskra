/**
 * The extension under Pi's events, with a stand-in for `iskra` that writes down how it was called.
 * Run it with `node --test contrib/pi/test/extension.test.ts` (Node.js 24).
 */

import assert from "node:assert/strict";
import type { EventEmitter } from "node:events";
import { chmodSync, existsSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { join } from "node:path";
import { after, afterEach, beforeEach, test } from "node:test";
import { contextOf, FakePi, type Session } from "./fake-pi.ts";

const dir = mkdtempSync(join(tmpdir(), "iskra-pi-"));
const bin = join(dir, "iskra");
const log = join(dir, "calls");
const bridgeLog = join(dir, "bridge");
after(() => rmSync(dir, { recursive: true, force: true }));

// Arguments end in \x1f and calls in \x1e, so neither spaces nor new lines in them get lost. The
// bridge of the pane's methods is not one of the calls: it runs next to them.
writeFileSync(
	bin,
	`#!/bin/sh
if [ "$1 $2" = "pane serve" ]; then
  [ -z "$FAKE_CALLS" ] || printf '%s\\n' "$FAKE_CALLS"
  { printf '%s ' "$@"; echo; cat; echo closed; } >> "${bridgeLog}"
  exit 0
fi
[ -z "$FAKE_HANG" ] || exec sleep 600
{
  printf '%s\\037' "$@"
  for last; do :; done
  [ "$last" != --stdin ] || cat
  printf '\\036'
} >> "${log}"
exit "\${FAKE_EXIT:-0}"
`,
);
chmodSync(bin, 0o755);
process.env.ISKRA_BIN = bin;
process.env.ISKRA_PANE = "7";

const { default: extension } = await import("../index.ts");
const { callsDone } = await import("../iskra.ts");

const PID = String(process.pid);
const ID = "0199c5f2-7a1e-7000-8000-000000000001";
const session = (over: Partial<Session> = {}): Session => ({ cwd: "/w/x", id: ID, file: "/s/one.jsonl", ...over });

/** Closes the sessions a test left open, each of which has a bridge running. */
const opened: (() => Promise<unknown>)[] = [];
afterEach(async () => {
	await Promise.all(opened.splice(0).map((close) => close()));
	await callsDone();
});

beforeEach(() => {
	process.env.ISKRA_PANE = "7";
	for (const name of ["FAKE_CALLS", "FAKE_HANG", "FAKE_EXIT"]) delete process.env[name];
	rmSync(log, { force: true });
	rmSync(bridgeLog, { force: true });
});

function load(): FakePi {
	const pi = new FakePi();
	extension(pi as never);
	return pi;
}

/** The calls so far, each as its arguments and then its standard input. */
async function calls(): Promise<string[][]> {
	await callsDone();
	if (!existsSync(log)) return [];
	const texts = readFileSync(log, "utf8").split("\x1e").slice(0, -1);
	return texts.map((text) => text.split("\x1f").filter((part, i, all) => part || i < all.length - 1));
}

/** The calls of one verb, without the verb. */
async function callsOf(verb: string): Promise<string[][]> {
	return (await calls()).filter(([v]) => v === verb).map((call) => call.slice(1));
}

async function start(over: Partial<Session> = {}, reason = "startup") {
	const pi = load();
	const ctx = contextOf(session(over));
	await pi.emit("session_start", { reason }, ctx);
	const emit = (type: string, event: object = {}) => pi.emit(type, event, ctx);
	opened.push(() => emit("session_shutdown", { reason: "reload" }));
	const user = (text: unknown) => emit("message_start", { message: { role: "user", content: text } });
	const assistant = (text: string, stopReason: string) =>
		emit("message_end", {
			message: {
				role: "assistant",
				content: [{ type: "thinking", thinking: "hm" }, ...(text ? [{ type: "text", text }] : [])],
				stopReason,
			},
		});
	return { pi, emit, user, assistant, settled: (aborted = false) => emit("agent_settled", { aborted }) };
}

test("does nothing outside iskra or without its CLI", () => {
	delete process.env.ISKRA_PANE;
	const outside = load();
	process.env.ISKRA_PANE = "7";
	renameSync(bin, `${bin}.gone`);
	const without = load();
	renameSync(`${bin}.gone`, bin);
	for (const pi of [outside, without]) {
		assert.equal(pi.handlers.size, 0);
		assert.equal(pi.commands.size, 0);
	}
	assert.notEqual(load().handlers.size, 0);
});

test("reports the conversation, and the next one in its place", async () => {
	const one = await start();
	const report = (id: string, file: string) =>
		["--app", "pi", "--id", id, "--transcript", file, "--cwd", "/w/x", "--owner", PID];
	assert.deepEqual(await callsOf("set-agent-session"), [report(ID, "/s/one.jsonl")]);

	for (const reason of ["new", "resume", "fork", "reload"]) {
		await one.emit("session_shutdown", { reason });
		rmSync(log, { force: true });
		await start({ id: `id-${reason}`, file: "/s/two.jsonl" }, reason);
		assert.deepEqual(await callsOf("set-agent-session"), [report(`id-${reason}`, "/s/two.jsonl")]);
	}
});

test("ends the conversation when the user quits, and only then", async () => {
	const quit = await start();
	await quit.emit("session_shutdown", { reason: "quit" });
	const ended = ["--clear", "--id", ID, "--owner", PID];
	assert.deepEqual((await callsOf("set-agent-session")).at(-1), ended);

	// Told to end, or without its terminal: the extension's listener must come before Pi's own,
	// so even a synchronous `session_shutdown` from Pi's handler sees `killed` and skips `--clear`.
	const sources: [EventEmitter, string][] = [
		[process, "SIGTERM"],
		[process, "SIGHUP"],
		[process.stdin, "error"],
		[process.stdout, "error"],
	];
	for (const [source, event] of sources) {
		rmSync(log, { force: true });
		const before = source.listeners(event);
		const killed = await start();
		const listeners = source.listeners(event);
		const added = listeners.filter((listener) => !before.includes(listener));
		assert.equal(added.length, 1, event);
		assert.equal(listeners[0], added[0], `${event} listener must be prepended ahead of Pi's`);
		added[0]();
		await killed.emit("session_shutdown", { reason: "quit" });
		assert.equal((await callsOf("set-agent-session")).length, 1, event);
		assert.deepEqual(source.listeners(event), before);
	}
});

test("reports nothing without a session file, or without Pi's interface", async () => {
	const unsaved = await start({ file: undefined });
	await unsaved.emit("session_shutdown", { reason: "quit" });
	assert.deepEqual(await callsOf("set-agent-session"), []);

	for (const mode of ["print", "json", "rpc"]) {
		rmSync(bridgeLog, { force: true });
		const { emit, user, assistant, settled } = await start({ mode });
		await user("hi");
		await emit("tool_result", { toolName: "write", input: { path: "a", content: "x" } });
		await assistant("Hello.", "stop");
		await settled();
		await emit("session_shutdown", { reason: "quit" });
		assert.deepEqual(await calls(), [], mode);
		assert.equal(existsSync(bridgeLog), false, mode);
	}
});

test("records a turn with the prompt and the last reply as they are", async () => {
	const { user, assistant, settled } = await start();
	const reply = "## Cause\n\n- a **stale** lock\n\n```sh\nrm 'x'\n```";
	await user([{ type: "text", text: "why does\nit hang" }, { type: "image" }]);
	await assistant("Looking.", "toolUse");
	// Sent while Pi works: still the same turn.
	await user("and be quick");
	await assistant(reply, "stop");
	await settled();
	assert.deepEqual(await callsOf("set-turn"), [
		["--begin", "--app", "pi", "--prompt", "why does\nit hang"],
		["--end", "--app", "pi", "--stdin", reply],
	]);
});

test("a message that waited for the reply is a turn of its own", async () => {
	const { user, assistant, settled } = await start();
	await user("one");
	await assistant("First.", "stop");
	await user("two");
	await assistant("Second.", "stop");
	await settled();
	assert.deepEqual(await callsOf("set-turn"), [
		["--begin", "--app", "pi", "--prompt", "one"],
		["--end", "--app", "pi", "--stdin", "First."],
		["--begin", "--app", "pi", "--prompt", "two"],
		["--end", "--app", "pi", "--stdin", "Second."],
	]);
});

test("a run that was stopped, failed or said nothing leaves no reply", async () => {
	const { emit, user, assistant, settled } = await start();
	const outcome = async (play: () => Promise<unknown>) => {
		rmSync(log, { force: true });
		await user("go");
		await play();
		return (await callsOf("set-turn")).slice(1);
	};
	const stopped = await outcome(async () => {
		await assistant("Half a rep", "aborted");
		await settled(true);
	});
	assert.deepEqual(stopped, [["--abort"]]);
	const failed = await outcome(async () => {
		await assistant("Half a rep", "error");
		await settled();
	});
	assert.deepEqual(failed, [["--abort"]]);
	const silent = await outcome(async () => {
		await assistant("", "stop");
		await settled();
	});
	assert.deepEqual(silent, [["--abort"]]);
	// Pi tried again by itself, and that worked.
	const retried = await outcome(async () => {
		await assistant("Half a rep", "error");
		await emit("agent_end", { messages: [] });
		await assistant("All of it.", "stop");
		await settled();
	});
	assert.deepEqual(retried, [["--end", "--app", "pi", "--stdin", "All of it."]]);
	// An errored partial reply must not leak if a retry finishes with no text.
	const retriedSilent = await outcome(async () => {
		await assistant("Half a rep", "error");
		await emit("agent_end", { messages: [] });
		await assistant("", "stop");
		await settled();
	});
	assert.deepEqual(retriedSilent, [["--abort"]]);
	// Multiple text blocks in one assistant message stay separated.
	const multiBlock = await outcome(async () => {
		await emit("message_end", {
			message: {
				role: "assistant",
				content: [
					{ type: "text", text: "First." },
					{ type: "text", text: "Second." },
				],
				stopReason: "stop",
			},
		});
		await settled();
	});
	assert.deepEqual(multiBlock, [["--end", "--app", "pi", "--stdin", "First.\n\nSecond."]]);
	const left = await outcome(() => emit("session_shutdown", { reason: "quit" }));
	assert.deepEqual(left, [["--abort"]]);
});

test("a skill is named by the command that was typed", async () => {
	const { user, assistant } = await start();
	const block = (name: string) => `<skill name="${name}" location="/s/SKILL.md">\nReferences.\n\nLong text\n</skill>`;
	for (const text of [block("review"), `${block("review")}\n\nthe parser`, `${block("iskra:merge")}\n\n--keep`]) {
		await user(text);
		await assistant("Done.", "stop");
	}
	const prompts = (await callsOf("set-turn")).filter(([op]) => op === "--begin").map((call) => call.at(-1));
	assert.deepEqual(prompts, ["/skill:review", "/skill:review the parser", "/iskra:merge --keep"]);
});

test("shows what Pi edits in the editor beside it", async () => {
	const { emit } = await start();
	const patch = [
		"--- src/a.rs",
		"+++ src/a.rs",
		"@@ -8,5 +8,6 @@",
		" context",
		" context",
		"-old",
		"+new",
		"+newer",
		" context",
		"@@ -30,2 +31,3 @@",
		" context",
		"+far below",
	].join("\n");
	const edit = { toolName: "edit", isError: false, input: { path: "src/a.rs", edits: [] } };
	await emit("tool_result", { ...edit, details: { diff: "", patch, firstChangedLine: 10 } });
	const removed = "@@ -3,3 +3,2 @@\n context\n-gone\n context\n";
	await emit("tool_result", { ...edit, details: { diff: "", patch: removed, firstChangedLine: 4 } });
	await emit("tool_result", { ...edit, isError: true });
	const write = (path: string, content: string) =>
		emit("tool_result", { toolName: "write", isError: false, input: { path, content } });
	await write("/tmp/b.txt", "1\n2\n3\n");
	await write("~/c.txt", "x\n".repeat(100));
	await emit("tool_result", { toolName: "read", isError: false, input: { path: "d" } });
	await emit("tool_result", { toolName: "custom", isError: false, input: undefined });

	const at = (path: string, from: string, to: string) =>
		["reveal", path, "--line", from, "--end-line", to, "--flash"];
	assert.deepEqual(await callsOf("editor"), [
		at("/w/x/src/a.rs", "10", "11"),
		at("/w/x/src/a.rs", "4", "4"),
		at("/tmp/b.txt", "1", "3"),
		at(join(homedir(), "c.txt"), "1", "25"),
	]);
	// Once in a while, so that a long run is not taken for a stuck one; the status is Pi's own.
	assert.deepEqual(await callsOf("set-status"), [["clear", "--id", "still-working"]]);
});

test("offers the skills, and merges a worktree on /iskra:merge", async () => {
	const pi = load();
	const [found] = await pi.emit("resources_discover", { cwd: "/w/x", reason: "startup" }, {});
	const names = found.skillPaths.map((path: string) => /^name: (.*)$/m.exec(readFileSync(join(path, "SKILL.md"), "utf8"))?.[1]);
	assert.deepEqual(names, ["iskra", "supervise"]);

	const merge = pi.commands.get("iskra:merge");
	await merge?.handler("--keep", contextOf(session()));
	await merge?.handler("", contextOf(session({ idle: false })));
	const [idle, busy] = pi.sent;
	assert.match(idle.text, /^<skill name="iskra:merge" location="\/.*merge\/SKILL\.md">\n/);
	assert.match(idle.text, /\*\*Arguments:\*\* `--keep`[\s\S]*iskra wt merge --dry-run[\s\S]*<\/skill>\n\n--keep$/);
	assert.doesNotMatch(idle.text, /disable-model-invocation/);
	assert.equal(idle.options?.deliverAs, undefined);
	assert.match(busy.text, /<\/skill>$/);
	assert.equal(busy.options?.deliverAs, "followUp");
});

test("shows its state on the pane and takes prompts there until the session closes", async () => {
	const call = (id: number, method: string, params: unknown) =>
		JSON.stringify({ type: "call", id, pane: 7, method, params });
	process.env.FAKE_CALLS = [
		call(1, "prompt", { text: "run the tests" }),
		call(2, "prompt", {}),
		call(3, "abort", null),
	].join("\n");
	let stopped: () => void = () => {};
	const aborted = new Promise<void>((resolve) => {
		stopped = resolve;
	});
	const { pi, emit } = await start({ idle: false, abort: () => stopped() });
	await aborted;
	await emit("model_select", { model: { id: "model-2" } });
	await emit("session_shutdown", { reason: "quit" });

	assert.deepEqual(pi.sent, [{ text: "run the tests", options: { deliverAs: "followUp" } }]);
	const [args, ...lines] = readFileSync(bridgeLog, "utf8").trimEnd().split("\n");
	assert.ok(args.startsWith(`pane serve --while-pid ${PID} --state model`), args);
	assert.equal(lines.pop(), "closed");
	const messages = lines.map((line) => JSON.parse(line));
	const states = messages.filter((m) => m.type === "set_state").map((m) => m.state);
	assert.deepEqual(states[0], { model: "model-1", thinking: "medium", busy: true, session_id: ID });
	assert.equal(states.at(-1).model, "model-2");
	const answers = messages.filter((m) => m.id);
	assert.deepEqual(answers, [
		{ id: 1, result: { queued: true } },
		{ id: 2, code: "invalid_params", error: "`text` must be a prompt" },
		{ id: 3, result: null },
	]);

	// When idle, `prompt` sends directly without `followUp`.
	rmSync(bridgeLog, { force: true });
	process.env.FAKE_CALLS = call(4, "prompt", { text: "now" });
	let gotPrompt: () => void = () => {};
	const prompted = new Promise<void>((resolve) => {
		gotPrompt = resolve;
	});
	const idlePi = load();
	idlePi.onUserMessage = () => gotPrompt();
	const idleCtx = contextOf(session({ idle: true }));
	await idlePi.emit("session_start", { reason: "startup" }, idleCtx);
	await prompted;
	await idlePi.emit("session_shutdown", { reason: "quit" });
	assert.deepEqual(idlePi.sent, [{ text: "now", options: { deliverAs: undefined } }]);
});

test("an iskra that fails or hangs does not disturb Pi", async () => {
	process.env.FAKE_EXIT = "1";
	const failing = await start();
	await failing.user("a\0b");
	await failing.assistant("Fine.", "stop");
	await failing.settled();
	// The prompt with a NUL starts no process; the calls after it still come.
	assert.deepEqual(await callsOf("set-turn"), [["--end", "--app", "pi", "--stdin", "Fine."]]);

	process.env.FAKE_HANG = "1";
	const hanging = await start();
	const before = performance.now();
	await hanging.user("hi");
	await hanging.assistant("Hello.", "stop");
	await hanging.settled();
	assert.ok(performance.now() - before < 500, "the handlers wait for nothing");
	// The call that hangs is given up, and the ones after it get their turn.
	delete process.env.FAKE_HANG;
	await callsDone();
	assert.deepEqual((await callsOf("set-turn")).at(-1), ["--end", "--app", "pi", "--stdin", "Hello."]);
});
