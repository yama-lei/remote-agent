// remote-agent: `/remote` opens a pi session whose file and shell tools act on an
// hc machine. The session lives in the folder `ra` keeps for that remote project,
// so `/resume` and `ra -a pi` see the same conversations. See docs/pi-remote-spec.md.

import { spawn } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import type { AssistantMessage } from "@earendil-works/pi-ai";
import {
	type BashOperations,
	type ExtensionAPI,
	type ExtensionCommandContext,
	type ExtensionContext,
	SessionManager,
} from "@earendil-works/pi-coding-agent";
import { truncateToWidth, visibleWidth } from "@earendil-works/pi-tui";
import {
	ago,
	count,
	joinDir,
	LOCAL_TOOLS,
	parentDir,
	parseArgs,
	type Remote,
	remoteOf,
	sessionName,
	shortPath,
	title,
} from "./core.ts";
import { type Item, pick } from "./picker.ts";

/** Survives session switches, which load the extension again. */
const shared = ((globalThis as any).__raRemote ??= {
	/** Session files `/remote` made, to be removed if nothing is said in them. */
	created: new Set<string>(),
	/** Project folders `/remote` has just prepared. */
	synced: new Set<string>(),
}) as { created: Set<string>; synced: Set<string> };

function program(name: string, override: string | undefined): string {
	if (override) return override;
	const file = process.platform === "win32" ? `${name}.exe` : name;
	const dirs = [...(process.env.PATH ?? "").split(delimiter), join(homedir(), ".local", "bin")];
	return dirs.map((d) => join(d, file)).find((p) => existsSync(p)) ?? name;
}

const raBin = () => program("ra", process.env.RA_BIN);
const hcBin = () => program("hc", process.env.RA_HC);

interface Listing {
	recent: { machine: string; cwd: string; agent: string; at: number }[];
	machines: { name: string; state: string }[];
	hc: boolean;
	install: string;
	error: string | null;
}

/** `!command` in a remote session runs in the project's folder on the machine. */
function remoteShell(remote: Remote): BashOperations {
	return {
		exec: (command, _cwd, { onData, signal, timeout }) =>
			new Promise((resolve, reject) => {
				const seconds = Math.min(Math.ceil(timeout || 600), 600);
				const child = spawn(
					hcBin(),
					["exec", "--on", remote.machine, "--cwd", remote.cwd, "--timeout", String(seconds),
						"--", "bash", "-lc", command],
					{ stdio: ["ignore", "pipe", "pipe"] },
				);
				const abort = () => child.kill();
				signal?.addEventListener("abort", abort, { once: true });
				child.stdout.on("data", onData);
				child.stderr.on("data", onData);
				child.on("error", reject);
				child.on("close", (code) => {
					signal?.removeEventListener("abort", abort);
					if (signal?.aborted) reject(new Error("aborted"));
					else resolve({ exitCode: code });
				});
			}),
	};
}

export default function (pi: ExtensionAPI) {
	/** Set while the current session is a remote one. */
	let remote: Remote | undefined;
	let machines: string[] = [];

	async function ra(args: string[], timeout = 120_000): Promise<{ out: string; notes: string[] }> {
		const result = await pi.exec(raBin(), args, { timeout });
		const notes = result.stderr.split("\n").map((l) => l.trim()).filter(Boolean);
		if (result.code !== 0 || result.killed) {
			throw new Error(notes.join("\n") || `\`ra ${args[0]}\` failed; is ra installed?`);
		}
		return { out: result.stdout.trim(), notes };
	}

	async function listing(): Promise<Listing> {
		const data = JSON.parse((await ra(["ls", "--json"], 40_000)).out) as Listing;
		machines = data.machines.filter((m) => m.state === "connected").map((m) => m.name);
		return data;
	}

	// ---------------------------------------------------------------- /remote

	async function chooseProject(ctx: ExtensionCommandContext) {
		const data = await listing();
		if (!data.hc) throw new Error(`hc not found. Install herdr-core:\n${data.install}`);
		if (data.error) ctx.ui.notify(data.error, "warning");
		type Choice = { machine: string; dir?: string };
		const items: Item<Choice>[] = data.recent.map((r) => ({
			label: `${r.machine}:${r.cwd}`,
			detail: `${ago(r.at * 1000)} · ${r.agent}`,
			value: { machine: r.machine, dir: r.cwd },
		}));
		items.push(...machines.map((name) => ({
			label: name,
			detail: "browse folders",
			value: { machine: name },
		})));
		if (items.length === 0) throw new Error("no connected machine; add one with: hc machine add user@host");
		return pick(ctx, "⇄ Remote project", items);
	}

	/** Walk the machine's folders; the chosen one, or undefined. */
	async function browse(ctx: ExtensionCommandContext, machine: string): Promise<string | undefined> {
		type Step = { use: string } | { go: string };
		let dir = "~";
		let last: string | undefined;
		for (;;) {
			ctx.ui.setStatus("ra-remote", `listing ${machine}:${dir} …`);
			const reply = JSON.parse((await ra(["dirs", machine, dir], 40_000)).out);
			ctx.ui.setStatus("ra-remote", undefined);
			if (reply.error) {
				if (last === undefined) throw new Error(`${machine}: ${reply.error}`);
				ctx.ui.notify(`${machine}: ${reply.error}`, "warning");
				dir = last;
				continue;
			}
			const here: string = reply.path;
			last = here;
			const items: Item<Step>[] = [{ label: "✓ Use this folder", value: { use: here }, pinned: true }];
			if (here !== "/") items.push({ label: "..", value: { go: parentDir(here) }, pinned: true });
			for (const d of reply.dirs as { name: string; git: boolean }[]) {
				items.push({
					label: `${d.name}/`,
					detail: d.git ? "git" : undefined,
					value: { go: joinDir(here, d.name) },
					hidden: d.name.startsWith("."),
				});
			}
			const step = await pick<Step>(ctx, `⇄ ${machine}:${here}`, items, {
				back: { go: parentDir(here) },
				typed: (text) =>
					/^[/~]/.test(text) ? { label: `go to ${text}`, value: { go: text } } : undefined,
			});
			if (!step) return undefined;
			if ("use" in step) return step.use;
			dir = step.go;
		}
	}

	/** An empty session of the project's folder, as a file pi can switch to. */
	function newSessionFile(shadow: string): string {
		const manager = SessionManager.create(shadow);
		const file = manager.getSessionFile()!;
		mkdirSync(dirname(file), { recursive: true });
		writeFileSync(file, `${JSON.stringify(manager.getHeader())}\n`, { flag: "wx" });
		shared.created.add(file);
		return file;
	}

	async function chooseSession(ctx: ExtensionCommandContext, shadow: string, where: string) {
		const past = (await SessionManager.list(shadow))
			.filter((s) => s.messageCount > 0)
			.sort((a, b) => b.modified.getTime() - a.modified.getTime());
		if (past.length === 0) return newSessionFile(shadow);
		const items: Item<string>[] = [{ label: "New session", value: "" }];
		items.push(...past.map((s) => ({
			label: truncateToWidth((s.name ?? s.firstMessage).replace(/\s+/g, " "), 70),
			detail: `${ago(s.modified.getTime())} · ${s.messageCount} messages`,
			value: s.path,
		})));
		const chosen = await pick(ctx, `⇄ ${where}`, items);
		return chosen === "" ? newSessionFile(shadow) : chosen;
	}

	async function openRemote(args: string, ctx: ExtensionCommandContext) {
		let { machine, dir } = parseArgs(args);
		if (!machine) {
			const chosen = await chooseProject(ctx);
			if (!chosen) return;
			({ machine, dir } = chosen);
		}
		dir ??= await browse(ctx, machine!);
		if (!dir) return;

		ctx.ui.setStatus("ra-remote", `preparing ${machine}:${dir} …`);
		const { out: shadow, notes } = await ra(["init", "-a", "pi", machine!, dir]);
		ctx.ui.setStatus("ra-remote", undefined);
		const target = remoteOf(shadow);
		if (!target) throw new Error(`ra made no project folder: ${shadow}`);

		const file = await chooseSession(ctx, shadow, `${target.machine}:${target.cwd}`);
		if (!file) return;
		shared.synced.add(shadow);
		await ctx.switchSession(file, {
			withSession: async (next) => {
				for (const note of notes) next.ui.notify(note, "warning");
			},
		});
	}

	pi.registerCommand("remote", {
		description: "Open a session on a remote machine: /remote [machine [dir]]",
		getArgumentCompletions: async (prefix) => {
			if (/\s/.test(prefix)) return null;
			if (machines.length === 0) await listing().catch(() => {});
			const found = machines.filter((m) => m.startsWith(prefix));
			return found.length ? found.map((m) => ({ value: m, label: m })) : null;
		},
		handler: async (args, ctx) => {
			if (!ctx.hasUI) return;
			await ctx.waitForIdle();
			try {
				await openRemote(args, ctx);
			} catch (error) {
				ctx.ui.setStatus("ra-remote", undefined);
				ctx.ui.notify(error instanceof Error ? error.message : String(error), "error");
			}
		},
	});

	// ------------------------------------------------------- a remote session

	// The folder's contents are ra's own copies; `ra -a pi` passes --approve for the same reason.
	pi.on("project_trust", (event) => ({ trusted: remoteOf(event.cwd) ? "yes" : "undecided" }));

	function dropLocalTools() {
		const active = pi.getActiveTools();
		const kept = active.filter((name) => !LOCAL_TOOLS.has(name));
		if (kept.length !== active.length) pi.setActiveTools(kept);
	}

	/** pi writes its own title right after a session starts or is renamed; ours goes after. */
	function retitle(ctx: ExtensionContext, target: Remote) {
		setTimeout(() => {
			// The session may be gone by now, and its context with it.
			if (remote === target) ctx.ui.setTitle(`${title(target)} · pi`);
		}, 100);
	}

	function decorate(ctx: ExtensionContext, target: Remote) {
		let branch = "";
		let redraw = () => {};
		const refreshBranch = async () => {
			const result = await pi.exec(
				hcBin(),
				["exec", "--on", target.machine, "--cwd", target.cwd, "--timeout", "10",
					"--", "git", "branch", "--show-current"],
				{ timeout: 15_000 },
			);
			branch = result.code === 0 ? result.stdout.trim() : "";
			redraw();
		};

		retitle(ctx, target);
		ctx.ui.setWidget("ra-remote", (_tui, theme) => ({
			invalidate() {},
			render(width: number): string[] {
				const badge = theme.fg("warning", theme.inverse(theme.bold(" ⇄ REMOTE ")));
				const name = theme.fg("warning", theme.bold(` ${target.machine} `));
				const room = width - visibleWidth(badge) - visibleWidth(name) - 2;
				const path = theme.fg("warning", `${shortPath(target.cwd, Math.max(20, room))} `);
				const text = badge + name + path;
				const fill = theme.fg("warning", "━".repeat(Math.max(0, width - visibleWidth(text))));
				return [truncateToWidth(text + fill, width)];
			},
		}));
		ctx.ui.setFooter((tui, theme, footer) => {
			redraw = () => tui.requestRender();
			return {
				dispose() {
					redraw = () => {};
				},
				invalidate() {},
				render(width: number): string[] {
					let input = 0;
					let output = 0;
					let cost = 0;
					for (const entry of ctx.sessionManager.getEntries()) {
						if (entry.type !== "message" || entry.message.role !== "assistant") continue;
						const usage = (entry.message as AssistantMessage).usage;
						input += usage.input;
						output += usage.output;
						cost += usage.cost.total;
					}
					const percent = ctx.getContextUsage()?.percent;
					const place =
						theme.fg("warning", `⇄ ${target.machine}:${shortPath(target.cwd, Math.max(20, width - 30))}`) +
						(branch ? theme.fg("dim", ` (${branch})`) : "");
					const used = theme.fg(
						"dim",
						`↑${count(input)} ↓${count(output)} $${cost.toFixed(3)} ${percent == null ? "?" : percent.toFixed(1)}%`,
					);
					const model = theme.fg("dim", `${ctx.model?.id ?? "no model"} • ${pi.getThinkingLevel()}`);
					const gap = " ".repeat(Math.max(1, width - visibleWidth(used) - visibleWidth(model)));
					const lines = [place, used + gap + model];
					const statuses = [...footer.getExtensionStatuses().values()];
					if (statuses.length) lines.push(statuses.join(" "));
					return lines.map((line) => truncateToWidth(line, width));
				},
			};
		});
		void refreshBranch();
		return refreshBranch;
	}

	let refresh: (() => Promise<void>) | undefined;

	/** The first thing said or run names the session. */
	function nameSession(ctx: ExtensionContext, first: string) {
		if (!remote || pi.getSessionName()) return;
		pi.setSessionName(sessionName(remote, first));
		if (ctx.mode === "tui") retitle(ctx, remote);
	}

	pi.on("session_start", (_event, ctx) => {
		remote = remoteOf(ctx.cwd);
		if (!remote) return;
		dropLocalTools();
		if (ctx.mode === "tui") refresh = decorate(ctx, remote);
	});

	pi.on("before_agent_start", (event, ctx) => {
		if (!remote) return;
		dropLocalTools();
		if (event.messageType === "user" && event.prompt) nameSession(ctx, event.prompt);
	});

	// The command may have switched branches.
	pi.on("agent_end", () => void refresh?.());
	pi.on("user_bash", (event, ctx) => {
		if (!remote) return;
		nameSession(ctx, `!${event.command}`);
		return { operations: remoteShell(remote) };
	});

	// In case something turned a local tool on again.
	pi.on("tool_call", (event) => {
		if (remote && LOCAL_TOOLS.has(event.toolName)) {
			return {
				block: true,
				reason: `${event.toolName} acts on the user's computer; in this session use the mcp__remote__* tools.`,
			};
		}
	});

	// `/resume` into a remote project: copy its instructions and skills again first.
	pi.on("session_before_switch", async (event, ctx) => {
		if (event.reason !== "resume" || !event.targetSessionFile) return;
		let cwd: string;
		try {
			cwd = JSON.parse(readFileSync(event.targetSessionFile, "utf8").split("\n", 1)[0]).cwd;
		} catch {
			return;
		}
		const target = remoteOf(cwd);
		if (!target || shared.synced.delete(cwd) || cwd === ctx.cwd) return;
		ctx.ui.setStatus("ra-remote", `syncing ${target.machine}:${target.cwd} …`);
		try {
			await ra(["sync", target.machine, target.cwd]);
		} catch (error) {
			ctx.ui.notify(`using the last copy: ${error instanceof Error ? error.message : error}`, "warning");
		}
		ctx.ui.setStatus("ra-remote", undefined);
	});

	pi.on("session_shutdown", (_event, ctx) => {
		remote = undefined;
		refresh = undefined;
		const file = ctx.sessionManager.getSessionFile();
		if (!file || !shared.created.has(file)) return;
		const spoken = ctx.sessionManager.getEntries().some((e) => e.type === "message" && e.message.role !== "system");
		if (spoken) shared.created.delete(file);
		else if (existsSync(file)) {
			unlinkSync(file);
			shared.created.delete(file);
		}
	});
}
