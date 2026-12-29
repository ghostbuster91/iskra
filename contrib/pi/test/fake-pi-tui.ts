/**
 * Stands in for `pi` in iskra's end-to-end scenarios: it loads the real extension and does what Pi
 * 1.12 does around it, as far as iskra can see. It takes Pi's arguments, writes Pi's session files,
 * reports its status itself (OSC 7501) once the terminal has answered its query, sends the
 * extension Pi's events in Pi's order, and ends like Pi on `/quit` and on a signal. There is no
 * model: the prompt says what the agent does.
 *
 *   edit <file>   write a line to the file with the `edit` tool, then reply
 *   ask           ask for permission, then reply
 *   work          use a tool after each empty line, until one says `stop`
 *   anything else reply to it
 */

import { randomUUID } from "node:crypto";
import { appendFileSync, copyFileSync, existsSync, mkdirSync, writeFileSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import extension from "../index.ts";
import { contextOf, FakePi, type Session } from "./fake-pi.ts";

const SESSIONS = process.env.FAKE_PI_SESSIONS ?? "sessions";
mkdirSync(SESSIONS, { recursive: true });
const fileOf = (id: string) => resolve(SESSIONS, `${id}.jsonl`);

const args = process.argv.slice(2);
const options = new Map<string, string>();
const messages: string[] = [];
while (args.length > 0) {
	const arg = args.shift() as string;
	if (arg === "--") messages.push(...args.splice(0));
	else if (arg.startsWith("--")) options.set(arg, args.shift() ?? "");
	else messages.push(arg);
}

const say = (text: string) => process.stdout.write(`${text.replaceAll("\n", "\r\n")}\r\n`);

let session: Session;
let pi: FakePi;
let ctx: ReturnType<typeof contextOf>;
let leaf: string | null = null;

function open(id: string) {
	session = { cwd: process.cwd(), id, file: fileOf(id), idle: true };
	leaf = null;
}

/** One entry of the session file. Like Pi, there is no file before there is a message. */
function record(message: object) {
	const file = session.file as string;
	if (!existsSync(file)) {
		const header = { type: "session", version: 3, id: session.id, cwd: session.cwd };
		writeFileSync(file, `${JSON.stringify(header)}\n`);
	}
	const id = randomUUID().slice(0, 8);
	appendFileSync(file, `${JSON.stringify({ type: "message", id, parentId: leaf, message })}\n`);
	leaf = id;
}

async function load(reason: string) {
	pi = new FakePi();
	extension(pi as never);
	ctx = contextOf(session);
	pi.onUserMessage = (text) => void prompt(text);
	await pi.emit("session_start", { reason }, ctx);
}

let answered = false;
let status = "\x1b]7501;state=idle:app=pi\x1b\\";
function report(state: string, more = "") {
	status = `\x1b]7501;state=${state}:app=pi${more}\x1b\\`;
	if (answered) process.stdout.write(status);
}

async function message(content: object) {
	const it = { role: "assistant", ...content };
	await pi.emit("message_end", { message: it }, ctx);
	record(it);
}

let nextLine: ((line: string) => void) | undefined;
const line = () => new Promise<string>((resolve) => { nextLine = resolve; });

async function useTool(name: string, input: object, details?: object) {
	await message({ content: [{ type: "toolCall", id: "c", name, arguments: input }], stopReason: "toolUse" });
	await pi.emit("tool_result", { toolName: name, input, details, isError: false, content: [] }, ctx);
	record({ role: "toolResult", toolCallId: "c", toolName: name, content: [], isError: false });
}

async function prompt(text: string) {
	session.idle = false;
	await pi.emit("agent_start", {}, ctx);
	report("working");
	const user = { role: "user", content: [{ type: "text", text }] };
	await pi.emit("message_start", { message: user }, ctx);
	record(user);

	const [verb, file] = text.split(" ");
	if (verb === "edit") {
		writeFileSync(file, "edited\n");
		const details = { patch: "@@ -0,0 +1 @@\n+edited", firstChangedLine: 1 };
		await useTool("edit", { path: file, edits: [] }, details);
	} else if (verb === "ask") {
		report("blocked", ":kind=permission");
		say("Allow bash?");
		await line();
		report("working");
	} else if (verb === "work") {
		say("busy");
		while ((await line()) !== "stop") await useTool("bash", { command: "true" });
	}

	const title = text.startsWith("<skill") ? "the skill" : text;
	const reply = `## Reply\n\n- to **${title}**`;
	// What is on the screen is not what the agent wrote.
	say(`● Reply\n  • to ${title}`);
	await message({ content: [{ type: "text", text: reply }], stopReason: "stop" });
	session.idle = true;
	await pi.emit("agent_settled", { aborted: false }, ctx);
	report("done");
}

async function quit() {
	await pi.emit("session_shutdown", { reason: "quit" }, ctx);
	if (answered) process.stdout.write("\x1b]7501;state=clear\x1b\\");
	process.exit(0);
}
for (const signal of ["SIGTERM", "SIGHUP"]) process.prependListener(signal, () => void quit());

async function submit(text: string) {
	if (nextLine) {
		const answer = nextLine;
		nextLine = undefined;
		answer(text);
		return;
	}
	const [, name, rest] = /^\/(\S+) ?(.*)$/.exec(text) ?? [];
	if (name === "quit") {
		await quit();
	} else if (name === "new") {
		await pi.emit("session_shutdown", { reason: "new" }, ctx);
		open(randomUUID());
		await load("new");
		say(`session ${session.id}`);
	} else if (name) {
		await pi.commands.get(name)?.handler(rest, ctx);
	} else if (text) {
		await prompt(text);
	}
}

let typed = "";
process.stdin.setRawMode(true);
process.stdin.setEncoding("utf8");
process.stdin.on("data", (data) => {
	typed += data;
	const rest = typed.replace(/\x1b\]7501;\?[^\x07\x1b]*(?:\x07|\x1b\\)/, "");
	if (rest !== typed) {
		answered = true;
		typed = rest;
		process.stdout.write(status);
	}
	typed = typed.replace(/\x1b\[20[01]~/g, "");
	for (let end = typed.indexOf("\r"); end >= 0; end = typed.indexOf("\r")) {
		const text = typed.slice(0, end);
		typed = typed.slice(end + 1);
		say(`> ${text}`);
		void submit(text);
	}
});
process.stdout.write("\x1b[?2004h\x1b]7501;?\x1b\\");

const source = options.get("--fork");
open(options.get("--session") ?? randomUUID());
if (source) copyFileSync(fileOf(source), session.file as string);
await load("startup");
say(`pi [${process.argv.slice(2).join(" ")}] in ${basename(session.cwd)}`);
if (messages.length > 0) await prompt(messages.join("\n"));
