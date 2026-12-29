/**
 * What Pi shows and offers on its pane (ADR-0030): `iskra pane state` has the model, the thinking
 * level, whether a run is active and the session id, and `iskra pane call` sends a prompt or stops
 * the run. One `iskra pane serve` for as long as the session is open; it ends with Pi.
 */

import { type ChildProcess, spawn } from "node:child_process";
import { createInterface } from "node:readline";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { ISKRA_BIN, within } from "./iskra.ts";

const STATE_KEYS = ["model", "thinking", "busy", "session_id"];

const METHODS = [
	["prompt", "Send Pi a prompt; it waits for the current run to end", '{"text":"string"}'],
	["abort", "Stop the current run", "{}"],
];

const CLOSE_TIMEOUT_MS = 1000;

export function servePane(pi: ExtensionAPI) {
	let bridge: ChildProcess | undefined;
	let closed: Promise<void> = Promise.resolve();
	let state: Record<string, unknown> = {};

	const send = (message: object) => {
		if (bridge?.stdin?.writable) bridge.stdin.write(`${JSON.stringify(message)}\n`);
	};

	const update = (change: Record<string, unknown>) => {
		state = { ...state, ...change };
		send({ type: "set_state", state });
	};

	const answer = (line: string, ctx: ExtensionContext) => {
		let call: { type?: string; id?: number; method?: string; params?: { text?: unknown } | null };
		try {
			call = JSON.parse(line);
		} catch {
			return;
		}
		if (call.type !== "call") return;
		const { id } = call;
		try {
			if (call.method === "abort") {
				ctx.abort();
				send({ id, result: null });
				return;
			}
			const text = call.params?.text;
			if (typeof text !== "string" || !text.trim()) {
				send({ id, code: "invalid_params", error: "`text` must be a prompt" });
				return;
			}
			const queued = !ctx.isIdle();
			pi.sendUserMessage(text, { deliverAs: queued ? "followUp" : undefined });
			send({ id, result: { queued } });
		} catch (error) {
			send({ id, error: String(error) });
		}
	};

	pi.on("session_start", (_event, ctx) => {
		if (ctx.mode !== "tui") return;
		const args = ["pane", "serve", "--while-pid", String(process.pid)];
		for (const key of STATE_KEYS) args.push("--state", key);
		for (const [name, description, schema] of METHODS) {
			args.push("--method", `${name}:${description}`, "--schema", `${name}=${schema}`);
		}
		const child = spawn(ISKRA_BIN, args, { stdio: ["pipe", "pipe", "ignore"] });
		bridge = child;
		closed = new Promise((resolve) => {
			child.on("error", () => resolve());
			child.on("close", () => resolve());
		});
		child.stdin.on("error", () => {});
		child.stdout.on("error", () => {});
		createInterface({ input: child.stdout }).on("line", (line) => answer(line, ctx));
		update({
			model: ctx.model?.id ?? null,
			thinking: ctx.thinkingLevel ?? null,
			busy: !ctx.isIdle(),
			session_id: ctx.sessionManager.getSessionId(),
		});
	});
	pi.on("model_select", (event) => update({ model: event.model.id }));
	pi.on("thinking_level_select", (event) => update({ thinking: event.level }));
	pi.on("agent_start", () => update({ busy: true }));
	pi.on("agent_settled", () => update({ busy: false }));

	pi.on("session_shutdown", async () => {
		const child = bridge;
		bridge = undefined;
		child?.stdin?.end();
		// It clears the state as it goes, which must not hit what the next session publishes.
		await within(CLOSE_TIMEOUT_MS, closed);
		child?.kill();
	});
}
