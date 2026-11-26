// Pure helpers of the remote-agent extension: no pi imports, so `node --test` can load them.

import { readFileSync } from "node:fs";
import { homedir } from "node:os";
import { join, relative, resolve, sep } from "node:path";

export interface Remote {
	machine: string;
	/** The project's folder on the machine. */
	cwd: string;
}

/** Tools of pi that act on this computer; a remote session must not have them. */
export const LOCAL_TOOLS = new Set(["read", "bash", "edit", "write", "grep", "find", "ls", "powershell"]);

/** ra's data folder, found the way `ra` finds it. */
export function dataHome(env: NodeJS.ProcessEnv = process.env, platform: string = process.platform): string {
	if (env.RA_HOME) return env.RA_HOME;
	if (platform === "win32" && env.LOCALAPPDATA) return join(env.LOCALAPPDATA, "ra");
	return join(env.XDG_DATA_HOME || join(homedir(), ".local", "share"), "ra");
}

/**
 * Whether `dir` is a project folder ra made: `<data>/projects/<machine>/<name>`.
 * A marker file anywhere else proves nothing: any cloned repository could ship one.
 */
export function isShadow(dir: string, home: string = dataHome()): boolean {
	const parts = relative(resolve(home, "projects"), resolve(dir)).split(sep);
	return parts.length === 2 && parts.every((p) => p !== "" && p !== "..");
}

/** What a session folder stands for, or undefined for a local one. */
export function remoteOf(dir: string, home: string = dataHome()): Remote | undefined {
	if (!isShadow(dir, home)) return undefined;
	try {
		const marker = JSON.parse(readFileSync(join(dir, ".ra", "project.json"), "utf8"));
		if (typeof marker.machine !== "string" || typeof marker.cwd !== "string") return undefined;
		return { machine: marker.machine, cwd: marker.cwd };
	} catch {
		return undefined;
	}
}

/** `/remote [<machine> [<dir>]]`; the dir is everything after the machine. */
export function parseArgs(args: string): { machine?: string; dir?: string } {
	const text = args.trim();
	if (!text) return {};
	const space = text.search(/\s/);
	if (space < 0) return { machine: text };
	return { machine: text.slice(0, space), dir: text.slice(space).trim() };
}

export function leaf(cwd: string): string {
	return cwd.replace(/\/+$/, "").split("/").pop() || "/";
}

export function title(remote: Remote): string {
	return `⇄ ${remote.machine}:${leaf(remote.cwd)}`;
}

/** The name a remote session gets from its first message, so `/resume` shows where it ran. */
export function sessionName(remote: Remote, prompt: string): string {
	const line = prompt.trim().split("\n")[0].trim();
	const short = [...line].length > 60 ? `${[...line].slice(0, 59).join("")}…` : line;
	return short ? `${title(remote)} · ${short}` : title(remote);
}

/** A long path keeps its first part and as much of its end as fits. */
export function shortPath(path: string, max: number): string {
	if (path.length <= max) return path;
	const parts = path.split("/");
	let tail = parts.pop() ?? "";
	const head = parts.slice(0, 2).join("/");
	while (parts.length > 2 && `${head}/…/${parts[parts.length - 1]}/${tail}`.length <= max) {
		tail = `${parts.pop()}/${tail}`;
	}
	return `${head}/…/${tail}`;
}

export function joinDir(dir: string, name: string): string {
	return `${dir.replace(/\/+$/, "")}/${name}`;
}

export function parentDir(dir: string): string {
	return dir.replace(/\/+$/, "").replace(/\/[^/]*$/, "") || "/";
}

export function count(n: number): string {
	if (n < 1000) return `${n}`;
	if (n < 1_000_000) return `${(n / 1000).toFixed(n < 10_000 ? 1 : 0)}k`;
	return `${(n / 1_000_000).toFixed(1)}M`;
}

export function ago(then: number, now: number = Date.now()): string {
	const s = Math.max(0, Math.floor((now - then) / 1000));
	for (const [unit, n] of [["d", 86400], ["h", 3600], ["m", 60]] as const) {
		if (s >= n) return `${Math.floor(s / n)}${unit} ago`;
	}
	return "just now";
}
