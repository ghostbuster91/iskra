/**
 * iskra integration for Pi (1.1 or later): the conversation of the pane, for `iskra fork`,
 * `resume` and `handoff`; each reply as clean text; the files Pi edits, in the Neovim beside it;
 * iskra's skills; and `/iskra:merge`.
 *
 * Install it with `pi install <this directory>`, or load it for one run with
 * `pi --extension <this directory>`.
 *
 * Outside iskra, or without the `iskra` binary, it registers nothing. In a run without Pi's
 * interface (`pi -p`, RPC), which is often one an agent in the same pane started, it reports
 * nothing.
 *
 * Pi's status is not reported here: Pi sends `working`, `blocked`, `done` and `error` itself
 * (OSC 7501) to a terminal that answers its query, as iskra does.
 */

import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { callsDone, insideIskra, iskra } from "./iskra.ts";
import { servePane } from "./pane.ts";

const SKILLS = join(dirname(fileURLToPath(import.meta.url)), "skills");

/** At most this much of a prompt: it names the turn, and a process takes no endless argument. */
const MAX_PROMPT_CHARS = 4000;

/** As many lines of a written file as `iskra editor reveal --from-claude-hook` flashes. */
const MAX_WRITTEN_LINES = 25;

const STILL_WORKING_EVERY_MS = 10_000;

export default function (pi: ExtensionAPI) {
	if (!insideIskra()) return;
	reportSession(pi);
	reportTurns(pi);
	reportEdits(pi);
	servePane(pi);
	offerSkills(pi);
	// After what the others report as they end.
	pi.on("session_shutdown", callsDone);
}

/** Which conversation the pane runs (ADR-0011, ADR-0037). */
function reportSession(pi: ExtensionAPI) {
	const owner = String(process.pid);
	let id: string | undefined;

	// Pi shuts down in the same way when it is told to end or loses its terminal as when the user
	// quits. Only the user ends a conversation: after a reboot, or when the daemon goes, `iskra
	// resume` is to bring it back. Pi has handlers for all of these, so prepending keeps nothing
	// from happening and ensures `killed` is set before Pi's own handler runs `session_shutdown`.
	let killed = false;
	const onKilled = () => {
		killed = true;
	};
	const signals = ["SIGTERM", "SIGHUP"] as const;
	const streams = [process.stdin, process.stdout, process.stderr];

	// Pi loads extensions again for `/new`, `/resume`, `/fork` and `/reload`, with another
	// `session_start`, so there is no event for a switch.
	pi.on("session_start", (_event, ctx) => {
		const file = ctx.sessionManager.getSessionFile();
		// Without a file (`--no-session`) there is nothing to fork or resume.
		if (ctx.mode !== "tui" || !file) return;
		id = ctx.sessionManager.getSessionId();
		for (const signal of signals) process.prependListener(signal, onKilled);
		for (const stream of streams) stream.prependListener("error", onKilled);
		const session = ["--app", "pi", "--id", id, "--transcript", file, "--cwd", ctx.cwd];
		iskra(["set-agent-session", ...session, "--owner", owner]);
	});

	pi.on("session_shutdown", (event) => {
		for (const signal of signals) process.off(signal, onKilled);
		for (const stream of streams) stream.off("error", onKilled);
		// The next `session_start` replaces it otherwise.
		if (id && event.reason === "quit" && !killed) {
			iskra(["set-agent-session", "--clear", "--id", id, "--owner", owner]);
		}
	});
}

/** What the user asked and what Pi replied (ADR-0010, the side channel of OSC 7502). */
function reportTurns(pi: ExtensionAPI) {
	let active = false;
	let open = false;
	let reply = "";
	let stopReason: string | undefined;

	const end = () => {
		if (!open) return;
		open = false;
		if (reply && stopReason !== "aborted" && stopReason !== "error") {
			iskra(["set-turn", "--end", "--app", "pi", "--stdin"], reply);
		} else {
			iskra(["set-turn", "--abort"]);
		}
	};

	pi.on("session_start", (_event, ctx) => {
		active = ctx.mode === "tui";
	});

	pi.on("message_start", (event) => {
		if (!active || event.message.role !== "user") return;
		// A message sent while Pi works joins the turn, unless Pi had finished its reply.
		if (open && (stopReason === undefined || stopReason === "toolUse")) return;
		end();
		open = true;
		reply = "";
		stopReason = undefined;
		const prompt = asTyped(textOf(event.message.content, "\n")).slice(0, MAX_PROMPT_CHARS);
		iskra(["set-turn", "--begin", "--app", "pi", ...(prompt ? ["--prompt", prompt] : [])]);
	});

	pi.on("message_end", (event) => {
		if (!open || event.message.role !== "assistant") return;
		stopReason = event.message.stopReason;
		if (stopReason !== "aborted" && stopReason !== "error") {
			reply = textOf(event.message.content, "\n\n") || reply;
		}
	});

	// Not `agent_end`: after that one Pi may still try again, compact, or go on with a queued
	// message.
	pi.on("agent_settled", (event) => {
		if (event.aborted) stopReason = "aborted";
		end();
	});

	pi.on("session_shutdown", () => {
		stopReason = "aborted";
		end();
	});
}

function textOf(content: string | readonly { type: string; text?: string }[], separator: string): string {
	if (typeof content === "string") return content.trim();
	return content
		.flatMap((block) => (block.type === "text" && block.text ? [block.text] : []))
		.join(separator)
		.trim();
}

/** The prompt as it was typed: Pi puts the whole skill in the place of `/skill:name args`. */
function asTyped(prompt: string): string {
	const skill = /^<skill name="([^"]+)"[\s\S]*\n<\/skill>([\s\S]*)$/.exec(prompt);
	if (!skill) return prompt;
	const [, name, args] = skill;
	return `${name === "iskra:merge" ? "/" : "/skill:"}${name} ${args.trim()}`.trim();
}

/** Follow mode: a Neovim in the same tab goes where Pi edits. */
function reportEdits(pi: ExtensionAPI) {
	let lastReport = 0;

	pi.on("tool_result", (event, ctx) => {
		if (ctx.mode !== "tui") return;
		// Pi reports `working` once for a whole run, and iskra takes an agent that has reported
		// nothing for `[agents] stall_after` for stuck. Clearing a record that does not exist is a
		// report that changes no status.
		if (Date.now() - lastReport > STILL_WORKING_EVERY_MS) {
			lastReport = Date.now();
			iskra(["set-status", "clear", "--id", "still-working"]);
		}

		if (event.isError || typeof event.input?.path !== "string") return;
		const path = resolve(ctx.cwd, event.input.path.replace(/^~(?=\/)/, homedir()));
		let lines: [number, number];
		if (event.toolName === "write") {
			const written = String(event.input.content ?? "").replace(/\n$/, "").split("\n").length;
			lines = [1, Math.min(written, MAX_WRITTEN_LINES)];
		} else if (event.toolName === "edit") {
			lines = editedLines(event.details);
		} else {
			return;
		}
		const [line, endLine] = lines.map(String);
		iskra(["editor", "reveal", path, "--line", line, "--end-line", endLine, "--flash"]);
	});
}

/** The first run of lines an edit has added, or the line where it only took some away. */
function editedLines(details: { patch?: string; firstChangedLine?: number } | undefined): [number, number] {
	const first = details?.firstChangedLine ?? 1;
	let after = first;
	let line = 0;
	for (const text of details?.patch?.split("\n") ?? []) {
		const hunk = /^@@ -\S+ \+(\d+)/.exec(text);
		if (hunk) {
			line = Number(hunk[1]);
		} else if (line > 0 && !text.startsWith("-") && !text.startsWith("\\")) {
			if (text.startsWith("+") && line === after) after++;
			line++;
		}
	}
	return [first, Math.max(first, after - 1)];
}

/** iskra's skills, and `/iskra:merge`, which `iskra wt finish` types. */
function offerSkills(pi: ExtensionAPI) {
	pi.on("resources_discover", () => ({
		skillPaths: ["iskra", "supervise"].map((name) => join(SKILLS, name)),
	}));

	pi.registerCommand("iskra:merge", {
		description: "Commit this worktree, merge it into its base branch and clean it up (--keep keeps it)",
		handler: async (args, ctx) => {
			const dir = join(SKILLS, "merge");
			const file = join(dir, "SKILL.md");
			const body = readFileSync(file, "utf8")
				.replace(/^---\n[\s\S]*?\n---\n/, "")
				.replaceAll("$ARGUMENTS", () => args)
				.trim();
			// The form Pi gives `/skill:name`, so it shows the name and not the whole text.
			const skill = `<skill name="iskra:merge" location="${file}">\nReferences are relative to ${dir}.\n\n${body}\n</skill>`;
			pi.sendUserMessage(args.trim() ? `${skill}\n\n${args.trim()}` : skill, {
				deliverAs: ctx.isIdle() ? undefined : "followUp",
			});
		},
	});
}
