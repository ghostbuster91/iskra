/** The part of Pi's extension API the extension uses, with events a test sends itself. */

type Handler = (event: any, ctx: any) => unknown;

export class FakePi {
	handlers = new Map<string, Handler[]>();
	commands = new Map<string, { description?: string; handler: (args: string, ctx: any) => Promise<void> }>();
	/** What the extension sent as the user, with the options it gave. */
	sent: { text: string; options?: { deliverAs?: string } }[] = [];
	/** What to do with it as well. */
	onUserMessage: (text: string) => void = () => {};

	on(type: string, handler: Handler) {
		this.handlers.set(type, [...(this.handlers.get(type) ?? []), handler]);
	}

	registerCommand(name: string, command: { handler: (args: string, ctx: any) => Promise<void> }) {
		this.commands.set(name, command);
	}

	sendUserMessage(text: string, options?: { deliverAs?: string }) {
		this.sent.push({ text, options });
		this.onUserMessage(text);
	}

	/** Runs the handlers one after the other, as Pi does, and returns what they returned. */
	async emit(type: string, event: object, ctx: object): Promise<any[]> {
		const results = [];
		for (const handler of this.handlers.get(type) ?? []) {
			results.push(await handler({ type, ...event }, ctx));
		}
		return results;
	}
}

export interface Session {
	mode?: string;
	cwd: string;
	id: string;
	/** None with `--no-session`. */
	file?: string;
	idle?: boolean;
	abort?: () => void;
}

/** The context Pi hands to every handler. */
export function contextOf(session: Session) {
	return {
		mode: session.mode ?? "tui",
		cwd: session.cwd,
		model: { id: "model-1" },
		thinkingLevel: "medium",
		isIdle: () => session.idle ?? true,
		abort: () => session.abort?.(),
		sessionManager: {
			getSessionId: () => session.id,
			getSessionFile: () => session.file,
		},
	};
}
