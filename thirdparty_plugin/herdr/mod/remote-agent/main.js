// Remote project: run Claude Code, Codex, pi, opencode or agy with its hands on
// any machine `ra` reaches (`ra://` host, `ssh://`, `--via`, `hc://`, or `local`
// when using a remote `--brain`). Paste any `ra://` or `ssh://` URI directly into
// the box to add a machine, toggle Brain in the header for reverse/3-way mode, or
// click "Hosts" to manage saved machines.

import { View, div } from "gpui-kit";
import { v_flex, h_flex, InputState, Input } from "gpui-base";
import { run, exec, home, theme, props, closeOverlay, notify } from "herdr";

const RA = "ra"; // on PATH; see the README's install step
const MISSING = "Could not run `ra`. Run install.sh (install.ps1 on Windows) from the remote-agent folder, then open this again.";
const ROOM = 13; // rows shown at once; the list follows the selection
const URI_RE = /^(ra|wss?|https?|ssh|hc):\/\//i;

const ago = (at) => {
  const s = Math.max(0, Date.now() / 1000 - (at || 0));
  if (s >= 86400) return `${Math.floor(s / 86400)}d ago`;
  if (s >= 3600) return `${Math.floor(s / 3600)}h ago`;
  if (s >= 60) return `${Math.floor(s / 60)}m ago`;
  return "just now";
};

export default class RemoteProject extends View {
  init(_props, cx) {
    this.cx = cx;
    this.filter = "";
    this.at = 0;
    this.recent = [];
    this.machines = [];
    this.savedHosts = [];
    this.agents = ["claude"];
    this.agent = "claude";
    this.agentChosen = false; // a recent project keeps its own agent until Tab
    this.brain = "local";     // "local" or a saved `kind === "host"` machine
    this.manage = false;      // host management sub-view
    this.resumable = [];      // agents that can open their list of conversations
    this.project = null;      // a chosen recent project, while asking which session
    this.machine = null;      // set while walking a machine's folders
    this.listing = null;      // { path, dirs: [{ name, git }] }
    this.busy = "Loading…";
    this.note = null;
    this.input = InputState.new({ placeholder: "Machine, project, ~/dir, or paste ra:// / ssh:// URI…" });
    this.input.on("change", (_e, cx) => { this.filter = this.input.value(); this.at = 0; this.note = null; cx.notify(); });
    this.input.on("submit", () => this.choose(this.rows()[this.at]));
    this.input.focus();
    cx.timer.after(600, () => this.input.focus());
    this.handle = cx.focus_handle();
    this.refresh();
  }

  refresh() {
    this.busy = "Loading…";
    this.cx.notify();
    this.cx.spawn(async (cx) => {
      try {
        const r = await exec(RA, ["ls", "--json"]);
        const got = JSON.parse(r.stdout);
        this.recent = got.recent ?? [];
        this.machines = got.machines ?? [];
        this.resumable = got.resumable ?? [];
        if (got.agents?.length) this.agents = got.agents;
        if (!this.agents.includes(this.agent)) this.agent = this.agents[0];
        try {
          const hr = await exec(RA, ["hosts", "--json"]);
          this.savedHosts = JSON.parse(hr.stdout) ?? [];
        } catch {
          this.savedHosts = [];
        }
        if (this.brain !== "local" && !this.brainChoices().includes(this.brain)) this.brain = "local";
        if (got.error) this.note = got.error;
      } catch {
        this.note = MISSING;
      }
      this.busy = null;
      cx.notify();
    });
  }

  brainChoices() {
    const hosts = this.machines.filter((m) => m.kind === "host").map((m) => m.name);
    return ["local", ...hosts];
  }

  nextBrain() {
    const all = this.brainChoices();
    if (all.length <= 1) return;
    this.brain = all[(all.indexOf(this.brain) + 1) % all.length];
  }

  close() {
    closeOverlay(props().overlay);
  }

  clear() {
    this.filter = "";
    this.at = 0;
    this.input.set_value("");
  }

  rows() {
    const f = this.filter.trim();
    if (URI_RE.test(f)) {
      return [{ kind: "add_uri", uri: f }];
    }
    if (this.manage) {
      const low = f.toLowerCase();
      return this.savedHosts
        .filter((h) => !low || h.name.toLowerCase().includes(low) || (h.target ?? "").toLowerCase().includes(low))
        .map((h) => ({ kind: "saved_host", ...h }));
    }
    if (this.project) {
      const agent = this.projectAgent();
      const all = [
        { kind: "session", session: "new", name: "New session" },
        { kind: "session", session: "continue", name: "Continue the last session" },
      ];
      if (this.resumable.includes(agent)) all.push({ kind: "session", session: "resume", name: "Resume a session…" });
      return all.filter((s) => s.name.toLowerCase().includes(f.toLowerCase()));
    }
    if (this.listing) {
      if (f.startsWith("/") || f.startsWith("~")) return [{ kind: "goto", path: f }];
      const dirs = this.listing.dirs;
      if (f) {
        const low = f.toLowerCase();
        return dirs
          .filter((d) => d.name.toLowerCase().includes(low) && (f.startsWith(".") || !d.name.startsWith(".")))
          .sort((a, b) => !a.name.toLowerCase().startsWith(low) - !b.name.toLowerCase().startsWith(low))
          .map((d) => ({ kind: "dir", ...d }));
      }
      const out = [{ kind: "open" }];
      if (this.listing.path !== "/") out.push({ kind: "parent" });
      return out.concat(dirs.filter((d) => !d.name.startsWith(".")).map((d) => ({ kind: "dir", ...d })));
    }
    const words = f.split(/\s+/).filter(Boolean);
    const folder = words.find((w) => w.startsWith("/") || w.startsWith("~")) ?? null;
    const terms = words.filter((w) => w !== folder).map((w) => w.toLowerCase());
    const has = (text) => terms.every((w) => text.toLowerCase().includes(w));
    const up = new Set(this.machines.filter((m) => m.state === "connected").map((m) => m.name));
    if (this.brain !== "local") up.add("local");
    const out = [];
    for (const r of this.recent) {
      if (up.has(r.machine) && has(`${r.machine}:${r.cwd}`) && (!folder || r.cwd.includes(folder.replace(/^~/, "")))) {
        out.push({ kind: "recent", ...r });
      }
    }
    if (this.brain !== "local" && has("local")) {
      out.push({ kind: "machine", machine: "local", transport: "local", cwd: folder, state: "connected", why: "this computer" });
    }
    for (const m of this.machines) {
      if (has(m.name)) {
        out.push({
          kind: up.has(m.name) ? "machine" : "down",
          machine: m.name,
          transport: m.kind ?? "hc",
          cwd: folder,
          state: m.state,
          why: m.why,
        });
      }
    }
    return out;
  }

  addUri(uri) {
    this.busy = "Connecting & adding host…";
    this.note = null;
    this.cx.notify();
    this.cx.spawn(async (cx) => {
      try {
        const r = await exec(RA, ["add", uri]);
        if (r.code && r.code !== 0) throw new Error(r.stderr || r.stdout || "ra add failed");
        notify({ title: "Host added", body: (r.stdout || uri).trim(), timeout: 3000 });
        this.clear();
        this.manage = false;
        this.refresh();
      } catch (e) {
        this.busy = null;
        this.note = String(e?.message ?? e);
        cx.notify();
      }
    });
  }

  removeHost(name) {
    this.busy = `Removing ${name}…`;
    this.note = null;
    this.cx.notify();
    this.cx.spawn(async (cx) => {
      try {
        await exec(RA, ["rm-host", name]);
        notify({ title: "Host removed", body: name, timeout: 2500 });
        this.refresh();
      } catch (e) {
        this.busy = null;
        this.note = String(e?.message ?? e);
        cx.notify();
      }
    });
  }

  // Read a folder on the machine and show it; `select` puts the cursor on that name.
  load(path, select) {
    this.busy = `Reading ${this.machine}:${path}…`;
    this.note = null;
    this.cx.notify();
    this.cx.spawn(async (cx) => {
      let got;
      try {
        const r = await exec(RA, ["dirs", this.machine, path]);
        got = JSON.parse(r.stdout);
      } catch {
        got = { error: "ra dirs failed" };
      }
      this.busy = null;
      if (got.error) {
        this.note = got.error;
        if (!this.listing) this.machine = null;
      } else {
        this.listing = got;
        this.clear();
        if (select) this.at = Math.max(0, this.rows().findIndex((r) => r.name === select));
      }
      this.input.focus();
      cx.notify();
    });
  }

  parent() {
    const path = this.listing?.path;
    if (!path || path === "/") return;
    const cut = path.lastIndexOf("/");
    this.load(cut <= 0 ? "/" : path.slice(0, cut), path.slice(cut + 1));
  }

  back() {
    if (this.filter) this.clear();
    else if (this.manage) this.manage = false;
    else if (this.project) this.project = null;
    else if (this.listing) { this.listing = null; this.machine = null; this.note = null; }
    else return this.close();
    this.cx.notify();
  }

  choose(r) {
    if (!r || this.busy) return;
    if (r.kind === "add_uri") return this.addUri(r.uri);
    if (r.kind === "saved_host") return this.removeHost(r.name);
    if (r.kind === "recent") { this.project = r; this.clear(); return this.cx.notify(); }
    if (r.kind === "session") return this.go(this.project.machine, this.project.cwd, this.projectAgent(), r.session);
    if (r.kind === "open") return this.go(this.machine, this.listing.path, this.agent);
    if (r.kind === "down") { this.note = `${r.machine} is not connected: ${r.why || r.state}`; return this.cx.notify(); }
    if (r.kind === "machine") { this.machine = r.machine; return this.load(r.cwd ?? "~"); }
    if (r.kind === "parent") return this.parent();
    if (r.kind === "goto") return this.load(r.path);
    if (r.kind === "dir") return this.load(`${this.listing.path === "/" ? "" : this.listing.path}/${r.name}`);
  }

  // The agent a recent project starts with: its own, until Tab or a click chooses another.
  projectAgent() {
    const own = this.project?.agent;
    return this.agentChosen || !this.agents.includes(own) ? this.agent : own;
  }

  go(machine, cwd, agent, session = "new") {
    this.close();
    const leaf = cwd.replace(/\/+$/, "").split("/").pop() || "/";
    const flag = { continue: ["-c"], resume: ["-r"] }[session] ?? [];
    const brainFlag = this.brain !== "local" ? ["--brain", this.brain] : [];
    const label = this.brain !== "local" ? `${this.brain}→${machine}:${leaf}` : `${machine}:${leaf}`;
    run("space.new", {
      name: label,
      folder: home(),
      machine: "",
      argv: [RA, ...brainFlag, "-a", agent, ...flag, machine, cwd],
    });
    notify({
      title: this.brain !== "local" ? `Brain ${this.brain} (${agent})` : `Remote ${agent}`,
      body: `${machine}:${cwd}`,
      timeout: 3000,
    });
  }

  nextAgent() {
    this.agent = this.agents[(this.agents.indexOf(this.agent) + 1) % this.agents.length];
    this.agentChosen = true;
  }

  render() {
    const t = theme();
    const rows = this.busy ? [] : this.rows();
    this.at = Math.max(0, Math.min(this.at, rows.length - 1));
    const top = Math.max(0, Math.min(this.at - ROOM + 1, rows.length - ROOM));
    const head = (text) => div().px(10).pt(8).pb(3).text_size(11).font_semibold().text_color(t.dim).child(text);
    const row = (r, i) => {
      const dim = r.kind === "down";
      let mark = " ", markColor = t.dim, name = "", rest = "", tail = "";
      if (r.kind === "add_uri") { mark = "+"; markColor = t.accent; name = "Add machine"; rest = r.uri.split("?")[0]; tail = "Enter to connect"; }
      else if (r.kind === "saved_host") { mark = "×"; markColor = t.blocked; name = r.name; rest = r.target ?? ""; tail = `${r.kind_label ?? r.kind} · Enter to remove`; }
      else if (r.kind === "recent") { mark = "●"; markColor = t.accent; name = r.machine; rest = r.cwd; tail = `${r.agent ?? "claude"} · ${ago(r.at)}`; }
      else if (r.kind === "machine") { mark = "+"; name = r.machine; rest = r.cwd ?? ""; tail = `${r.transport ?? "hc"} · ${r.cwd ? "go to folder" : "browse"}`; }
      else if (r.kind === "down") { mark = "×"; markColor = t.blocked; name = r.machine; tail = r.state ?? "down"; }
      else if (r.kind === "open") { mark = "✓"; markColor = t.done ?? t.accent; name = "Open this folder"; rest = this.listing.path; tail = this.brain !== "local" ? `${this.brain}→${this.agent}` : this.agent; }
      else if (r.kind === "parent") { mark = "←"; name = ".."; tail = "up one folder"; }
      else if (r.kind === "session") { mark = r.session === "new" ? "+" : "↻"; markColor = t.accent; name = r.name; tail = this.projectAgent(); }
      else if (r.kind === "goto") { mark = "→"; markColor = t.accent; name = `Go to ${r.path}`; }
      else { name = `${r.name}/`; tail = r.git ? "git" : ""; }
      return h_flex()
        .id(`ra-${i}`)
        .mx(4).px(10).h(30).flex_none().rounded(7).gap(10).items_center().cursor_pointer()
        .when(i === this.at, (el) => el.bg(t.hover))
        .hover((s) => s.bg(t.hover))
        .on_click(() => this.choose(r))
        .child(div().w(12).flex_none().text_color(markColor).child(mark))
        .child(div().flex_none().when(r.kind !== "dir", (el) => el.font_semibold()).text_color(dim ? t.dim : t.foreground).child(name))
        .child(div().flex_1().truncate().text_color(t.muted).child(rest))
        .child(div().flex_none().text_size(11).text_color(t.dim).child(tail));
    };
    const list = [];
    rows.slice(top, top + ROOM).forEach((r, k) => {
      const i = top + k;
      const first = !this.listing && !this.project && !this.manage && r.kind !== "add_uri";
      if (first && r.kind === "recent" && i === 0) list.push(head("Recent"));
      if (first && r.kind !== "recent" && (i === 0 || rows[i - 1].kind === "recent")) list.push(head("Machines"));
      if (this.manage && i === 0) list.push(head("Saved hosts (paste ra:// or ssh:// above to add; Enter removes)"));
      list.push(row(r, i));
    });
    const chip = (a) =>
      div()
        .id(`agent-${a}`)
        .px(8).h(22).flex().items_center().rounded(6).text_size(11.5).cursor_pointer()
        .when(a === this.agent, (el) => el.bg(t.accent).text_color(t.background).font_semibold())
        .when(a !== this.agent, (el) => el.text_color(t.muted).hover((s) => s.bg(t.hover)))
        .on_click((_e, cx) => { this.agent = a; this.agentChosen = true; cx.notify(); })
        .child(a);
    const brainChoices = this.brainChoices();
    const brainChip = brainChoices.length > 1
      ? div()
          .id("brain-toggle")
          .px(8).h(22).flex().items_center().rounded(6).text_size(11.5).cursor_pointer()
          .border_1().border_color(this.brain !== "local" ? t.accent : t.border)
          .text_color(this.brain !== "local" ? t.accent : t.muted)
          .on_click((_e, cx) => { this.nextBrain(); cx.notify(); })
          .child(`brain:${this.brain}`)
      : null;
    const manageBtn = div()
      .id("manage-hosts")
      .px(8).h(22).flex().items_center().rounded(6).text_size(11.5).cursor_pointer()
      .when(this.manage, (el) => el.bg(t.hover).text_color(t.foreground).font_semibold())
      .when(!this.manage, (el) => el.text_color(t.muted).hover((s) => s.bg(t.hover)))
      .on_click((_e, cx) => { this.manage = !this.manage; this.clear(); cx.notify(); })
      .child(this.manage ? "Done" : "Hosts");

    const title = this.manage
      ? "Manage hosts"
      : this.project
        ? `${this.project.machine}:${this.project.cwd}`
        : this.listing
          ? `${this.machine}:${this.listing.path}`
          : "Remote project";
    const empty = this.busy ?? (!rows.length
      ? (this.filter || this.listing || this.project
          ? "Nothing matches."
          : this.manage
            ? "No saved hosts. Paste a ra:// or ssh:// URI above to add one."
            : this.note
              ? ""
              : "No machines yet. Paste a ra:// or ssh:// URI above to add one.")
      : null);

    return v_flex()
      .id("remote-agent")
      .track_focus(this.handle)
      .w_full().min_h(0).p(18).gap(10)
      .bg(t.popover)
      .text_size(13)
      .on_key_down((e, cx) => {
        const k = e.key;
        if (k === "escape") this.back();
        else if (k === "tab") this.nextAgent();
        else if (k === "backspace" && !this.filter && this.project) this.project = null;
        else if (k === "backspace" && !this.filter && this.listing) this.parent();
        else if (k === "down" && rows.length) this.at = (this.at + 1) % rows.length;
        else if (k === "up" && rows.length) this.at = (this.at + rows.length - 1) % rows.length;
        else return;
        cx.stop_propagation();
        cx.notify();
      })
      .child(h_flex().items_center().gap(6)
        .child(div().flex_1().truncate().text_size(15).font_semibold().text_color(t.foreground).child(title))
        .when(Boolean(brainChip), (el) => el.child(brainChip))
        .child(manageBtn)
        .children(this.agents.map(chip)))
      .child(h_flex().h(36).flex_none().px(10).items_center().rounded(9).border_1().border_color(t.accent).bg(t.background)
        .child(Input.new(this.input).flex_1().h_full().text_size(12.8).text_color(t.foreground)))
      .when(Boolean(this.note), (el) => el.child(div().px(10).text_size(11.5).text_color(t.blocked).child(this.note ?? "")))
      .child(v_flex().id("ra-list").min_h(0).children(list))
      .when(Boolean(empty), (el) => el.child(div().px(10).pb(4).text_size(12).text_color(t.dim).child(empty ?? "")))
      .child(h_flex().px(10).pt(2).text_size(11).text_color(t.dim)
        .child(div().flex_1().child(
          this.manage
            ? "Paste ra:// or ssh:// URI to add · Enter removes · Esc back"
            : this.project
              ? "↑↓ move · Enter start · Tab agent · Esc back"
              : this.listing
                ? "↑↓ move · Enter choose · Backspace up · Tab agent · Esc back"
                : "↑↓ move · Enter choose · Paste ra:// or ssh:// to add · Tab agent · Esc close"))
        .when(rows.length > ROOM, (el) => el.child(div().child(`${this.at + 1}/${rows.length}`))));
  }
}
