/** Running the `iskra` CLI without getting in Pi's way: never on its event loop, never loud. */

import { spawn } from "node:child_process";
import { accessSync, constants, statSync } from "node:fs";
import { delimiter, join } from "node:path";

/** `iskra` binary to call; the Nix-built extension pins this to the matching store path. */
export const ISKRA_BIN = process.env.ISKRA_BIN || "iskra";

/** Longer than any answer of the daemon takes. One that hangs must not pile up processes. */
const CALL_TIMEOUT_MS = 2000;

/** Whether Pi runs in a pane of iskra, on a machine that has the `iskra` CLI. */
export function insideIskra(): boolean {
	if (!process.env.ISKRA_PANE) return false;
	const candidates = ISKRA_BIN.includes("/")
		? [ISKRA_BIN]
		: (process.env.PATH ?? "")
				.split(delimiter)
				.filter(Boolean)
				.map((dir) => join(dir, ISKRA_BIN));
	return candidates.some((file) => {
		try {
			if (!statSync(file).isFile()) return false;
			accessSync(file, constants.X_OK);
			return true;
		} catch {
			return false;
		}
	});
}

/** Resolves once the call is over, whether or not it worked: a report that got lost is no error. */
function run(args: string[], input?: string): Promise<void> {
	return new Promise((resolve) => {
		try {
			const child = spawn(ISKRA_BIN, args, {
				// Nothing of it may reach the terminal Pi draws on.
				stdio: [input === undefined ? "ignore" : "pipe", "ignore", "ignore"],
				timeout: CALL_TIMEOUT_MS,
				killSignal: "SIGKILL",
			});
			child.on("error", () => resolve());
			child.on("close", () => resolve());
			child.stdin?.on("error", () => {});
			child.stdin?.end(input);
		} catch {
			// Arguments no process can be started with, such as one with a NUL.
			resolve();
		}
	});
}

let last: Promise<void> = Promise.resolve();

/** Run `iskra` with `args`, after the calls before it: a turn has to begin before it ends. */
export function iskra(args: string[], input?: string): void {
	last = last.then(() => run(args, input));
}

/** Wait until every call so far is over, but not for long: Pi is about to exit. */
export function callsDone(): Promise<void> {
	return within(CALL_TIMEOUT_MS, last);
}

export function within(ms: number, work: Promise<void>): Promise<void> {
	return new Promise((resolve) => {
		const timer = setTimeout(resolve, ms);
		void work.then(() => {
			clearTimeout(timer);
			resolve();
		});
	});
}
