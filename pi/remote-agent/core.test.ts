import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { dataHome, isShadow, parentDir, parseArgs, remoteOf, sessionName, shortPath } from "./core.ts";

test("only a folder ra made counts as remote", () => {
	const home = mkdtempSync(join(tmpdir(), "ra-pi-"));
	const marker = JSON.stringify({ machine: "a100", cwd: "/srv/api", agent: "pi" });
	const make = (...parts: string[]) => {
		const dir = join(home, ...parts);
		mkdirSync(join(dir, ".ra"), { recursive: true });
		writeFileSync(join(dir, ".ra", "project.json"), marker);
		return dir;
	};
	try {
		const shadow = make("projects", "a100", "api-12345678");
		assert.deepEqual(remoteOf(shadow, home), { machine: "a100", cwd: "/srv/api" });
		// A repository that ships its own marker must not be trusted or redirected.
		assert.equal(remoteOf(make("cloned-repo"), home), undefined);
		assert.equal(remoteOf(make("projects", "a100", "api-12345678", "sub"), home), undefined);
		assert.equal(isShadow(join(home, "projects", "a100", "..", "..", "x"), home), false);
		writeFileSync(join(shadow, ".ra", "project.json"), "{}");
		assert.equal(remoteOf(shadow, home), undefined);
	} finally {
		rmSync(home, { recursive: true });
	}
});

test("the data folder is the one ra uses", () => {
	assert.equal(dataHome({ RA_HOME: "/r", XDG_DATA_HOME: "/x" }, "linux"), "/r");
	assert.equal(dataHome({ XDG_DATA_HOME: "/x" }, "linux"), join("/x", "ra"));
	assert.equal(dataHome({ LOCALAPPDATA: "/l" }, "win32"), join("/l", "ra"));
});

test("arguments keep a folder with spaces whole", () => {
	assert.deepEqual(parseArgs("  "), {});
	assert.deepEqual(parseArgs("a100"), { machine: "a100" });
	assert.deepEqual(parseArgs("a100  ~/my proj "), { machine: "a100", dir: "~/my proj" });
});

test("session names say where the session ran", () => {
	const remote = { machine: "a100", cwd: "/srv/api/" };
	assert.equal(sessionName(remote, "fix the bug\nplease"), "⇄ a100:api · fix the bug");
	assert.equal(sessionName(remote, "x".repeat(80)), `⇄ a100:api · ${"x".repeat(59)}…`);
	assert.equal(sessionName(remote, " "), "⇄ a100:api");
});

test("paths", () => {
	assert.equal(shortPath("/data/u/proj", 40), "/data/u/proj");
	assert.equal(shortPath("/data/u/very/deep/tree/of/proj", 20), "/data/…/tree/of/proj");
	assert.equal(parentDir("/a/b/"), "/a");
	assert.equal(parentDir("/a"), "/");
});
